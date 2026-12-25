# AWS Disaster Recovery Runbook

> **Scope:** Post-go-live emergency procedures. Use when something is
> actively broken — DO NOT use this as a first-time setup guide
> (see `aws-deploy.md` for that).

## Quick reference — What's broken?

| Symptom | Jump to |
|---|---|
| Telegram alert: "QuestDB disconnected > 30s" | [§1. QuestDB outage](#1-questdb-outage) |
| Telegram alert: "Pool watchdog HALT" | [§2. WebSocket pool halted](#2-websocket-pool-halted) |
| Telegram alert: "Order update WebSocket down > 60s" | [§3. Order update WS down](#3-order-update-ws-down) |
| systemctl status tickvault: inactive (crashed) | [§4. App crash, no auto-restart](#4-app-crash-no-auto-restart) |
| EC2 instance is unreachable (SSH + SSM both fail) | [§5. Instance unreachable](#5-instance-unreachable) |
| The box or its disk is gone for good | [§5b. Build a new one](#5b-the-box-or-its-disk-is-lost-build-a-new-one) |
| Dhan 807/DH-901 authentication errors | [§6. Token expired](#6-token-expired) |
| Dhan 805 "too many requests" | [§7. Rate-limited by Dhan](#7-rate-limited-by-dhan) |
| Disk full on /opt/tickvault/data/spill | [§8. Spill disk full](#8-spill-disk-full) |
| Running instance unexpectedly during 15:30-08:00 IST (off-hours) | [§9. Unexpected running instance](#9-unexpected-running-instance) |
| 8+ Dependabot CVEs flagged on branch | [§10. Dependabot CVE surge](#10-dependabot-cve-surge) |
| Need to roll back a bad deploy mid-day | [§11. Emergency rollback](#11-emergency-rollback) |
| The root disk is lost or unreadable | [§12. Root disk lost](#12-root-disk-lost) |

---

## §1. QuestDB outage

**Symptom:** Telegram `tv-questdb-disconnected` alert firing. Ticks are
still being ingested (ring buffer + spill absorbs them), but the
`ticks` table is not receiving writes.

**Immediate action:**

```bash
# 1. Open SSM session
aws ssm start-session --region ap-south-1 --target $INSTANCE_ID

# 2. Check docker
sudo -i
docker ps | grep tv-questdb
docker logs --tail 100 tv-questdb

# 3. If QuestDB is unresponsive, restart it
docker restart tv-questdb
sleep 10
docker exec tv-questdb curl -s localhost:9000/exec?query=SELECT+1

# 4. Watch the writer reconnect
journalctl -u tickvault -f | grep -E 'questdb|QuestDB'
# Expected: 'S3-1: QuestDB reconnected' within 2s of docker restart
```

**What the app is doing while QDB is down** (corrected 2026-12-24):
- Every packet is written to the frame log on disk as it arrives, then folded
- Rows the database refuses go to `/opt/tickvault/data/spill/ticks/ticks-<feed>-<hour>.ilp`
  (depth: `data/spill/depth/`)
- Once the database is back the app replays those files by itself

**How long it can last:** until the disk fills. The two disk alarms (§8) come
first. Earlier text here promised "20 hours, zero ticks lost" from a memory
buffer that no longer exists and a test that is not in the repository.

**Do NOT:**
- `docker kill` tv-questdb (use `restart` — kill skips the WAL flush)
- Delete spill files manually — the app replays them on reconnect
- Restart tickvault just because QDB is down — the writer handles it itself

---

## §2. WebSocket pool halted

**Symptom:** Telegram alert "S4-T1a FATAL: pool watchdog fired Halt
verdict". The app exited with status 2. systemd should auto-restart
within 3 seconds per `deploy/systemd/tickvault.service:Restart=always`.

**Root causes:**
1. All 5 Dhan WebSocket connections failed repeatedly for >300 seconds
2. Token expired AND token renewal failed (see §6)
3. Dhan side outage (check Dhan status page)

**Immediate action:**

```bash
# 1. Verify systemd restarted the app
aws ssm start-session --region ap-south-1 --target $INSTANCE_ID
systemctl status tickvault
# Expected: active (running)

# 2. Check how many times it's been restarted today
journalctl -u tickvault --since today | grep 'pool watchdog fired Halt' | wc -l

# 3. If restart loop > 3 in 10 minutes, halt the app to prevent thrashing
systemctl stop tickvault

# 4. Investigate
journalctl -u tickvault --since '15 minutes ago' | grep -E 'ERROR|FATAL' | tail -50
```

**Common causes + fixes:**
- **Token expired:** see §6
- **Dhan outage:** check https://dhanhq.co/status and wait
- **Static IP rejected:** Dhan's static IP cooldown hit (7 days). Verify
  `ordersAllowed: true` via `GET /v2/ip/getIP`

---

## §3. Order update WS down

**Symptom:** Telegram alert `tv-order-update-ws-down` (> 60 seconds
disconnected). **Fills may be silently lost.**

This is more serious than §2 because fill confirmations arrive on this
WS. If we miss a fill, the OMS state machine gets out of sync with Dhan.

**Immediate action:**

```bash
# 1. Check OMS position drift
aws ssm start-session --region ap-south-1 --target $INSTANCE_ID
# In the session:
curl http://localhost:3001/api/stats | jq '.oms_positions_count'

# 2. Reconcile with Dhan
curl -H "access-token: $TOKEN" https://api.dhan.co/v2/orders | jq '.[] | select(.orderStatus != "TRADED")'

# 3. If drift detected, halt trading immediately
curl -X POST "https://api.dhan.co/v2/killswitch?killSwitchStatus=ACTIVATE" \
  -H "access-token: $TOKEN"
```

---

## §4. App crash, no auto-restart

**Symptom:** `systemctl status tickvault` shows `inactive (dead)` and
Restart counter is high or hit the burst limit.

```bash
# 1. Clear the restart burst counter
systemctl reset-failed tickvault

# 2. Start manually
systemctl start tickvault

# 3. Watch the first 60 seconds
journalctl -u tickvault -f
```

If it immediately crashes again, the issue is a code or config bug —
see §11 for rollback.

---

## §5. Instance unreachable

**Symptom:** Both `aws ssm start-session` and SSH time out. The CloudWatch
operator-health dashboard shows no fresh metrics (the EC2 host stopped
reporting).

**Likely causes:** kernel panic, network layer issue, EC2 hardware fault.

```bash
# 1. Check instance status from AWS API
aws ec2 describe-instance-status --region ap-south-1 --instance-ids $INSTANCE_ID

# 2. If System Check failed, force-reboot via the EC2 console:
aws ec2 reboot-instances --region ap-south-1 --instance-ids $INSTANCE_ID

# 3. If still unreachable after 5 minutes, stop + start (moves to new host):
aws ec2 stop-instances --region ap-south-1 --instance-ids $INSTANCE_ID
aws ec2 wait instance-stopped --region ap-south-1 --instance-ids $INSTANCE_ID
aws ec2 start-instances --region ap-south-1 --instance-ids $INSTANCE_ID
```

**NOTE:** `stop-instances` does NOT release the Elastic IP (it stays
bound while stopped for EIPs, though you pay Rs 0.005/hr when the
instance is stopped). After `start-instances` the same IP returns —
Dhan's static-IP whitelist stays valid.

If the box comes up and its disk is 100% full, run the
`emergency-fs-recover.yml` workflow. It starts the recovery program already on
the box (`tickvault-host host-tuning fs-recover`) and deletes no captured data.
If that fails too, or the disk cannot be read or is gone,
go to §5b.

## §5b. The box or its disk is lost: build a new one

**Status, 2026-12-24: written, never practised end to end.** The minutes below
are blank until the first practice fills them in; do not quote a recovery time
before that. Trading is paper only today, so step 1 matters once real orders
exist.

What survives a dead disk, all in the cold bucket `tv-prod-cold`:

| What | Where | How fresh |
|---|---|---|
| Order rows (orders, fills, profit and loss) | `order-records/<day>/`, read the highest `seal-<n>.json` | the last evening the box was up after 16:02 IST |
| The paper book (`trading-safety.state.json`) | `state-backup/trading-safety/<day>/`, the last name is the newest, but a new box writes its own EMPTY book there within a minute of starting: use the name in its `order_state_missing_here` line (or the last copy from before the new box started) | about a minute after each change |
| Ticks, quotes, candles | `questdb-partitions/`, read `_daily/<day>/DONE` first | the last evening whose `DONE` exists |
| Raw market frames | `raw-frames/<day>/` | **today's can be missing**: they normally upload after 15:45 IST |
| The program | `deploys/` | the last deploy |

| # | Step | How to know it worked | Minutes |
|---|---|---|---|
| 1 | Close every open position in the **Dhan app** on the phone. Do not wait for the new box | The Dhan app shows no open position | |
| 2 | Look at the old disk before replacing anything. `delete_on_termination = false` and termination protection keep the volume; note its id. It may still be readable from another box | You have the volume id written down | |
| 3 | New box from Terraform (`terraform-apply.yml`): same type (r8g.large). If AWS says there is no capacity, change `availability_zone` to another letter and apply again. **A new zone never brings the old disk with it** | The instance is running | |
| 4 | Same fixed address. Terraform refuses to destroy it (`prevent_destroy`); attach it to the new box. If it is really lost, Dhan accepts a new address only after a 7-day wait, so real orders stop for that long | `GET /v2/ip/getIP` shows the old address | |
| 5 | Deploy with the normal workflow (`deploy-aws.yml`). The app makes its own empty tables | The app is up, `/health` answers | |
| 6 | **Compare with Dhan before trusting the book.** The new box starts with an EMPTY book and logs `order_state_missing_here` with the name of the newest copy. Put that copy back at `data/state/trading-safety.state.json` (app stopped) only when it is from after the last 16:00 IST and matches what Dhan shows. An older copy can bring closed positions back: leave it | The book and Dhan's positions list agree | |
| 7 | Order rows: set `[partition_retention] restore_order_days = ["<day>"]` for each lost day, deploy, and leave the box up past 16:02 IST. The rows go back into their tables and the next try checks them against the seal. Empty the list again afterwards | The log says the rows were put back, and no `order_records_database_lost_rows` follows | |
| 8 | Market data: needed only for research. **Nothing in this repository loads a full market day back into the database.** Read the files from S3 | | |
| 9 | Allow trading only when 1, 4, 5 and 6 are done | | |

**Which copy counts when two disagree:** the file the newest `seal-<n>.json`
(order rows) or the manifest behind `_daily/<day>/DONE` (market data) names, by
its SHA-256. If the manifest names a partition twice, the latest `copied_at_ist`
wins. A file nobody names (a `.sha-...` side copy) is kept as history.

**What this guide does not solve:**

- The whole Mumbai region is down: the box and every copy are in the same
  region. There is no second copy elsewhere.
- An account administrator can delete the copies: the bucket keeps old versions
  but has no lock.
- Rows and raw frames of the session that was running when the disk died.

**Practice.** Once, on a weekend, with a temporary box that sends no orders and
never logs in to Dhan; delete it the same day. It costs money, so the owner says
yes first. Fill in the Minutes column. The monthly restore drill
(`order_records_boot`) covers reading the files back, not building a box.

---

## §6. Token expired

**Symptom:** Dhan 807 / DH-901 errors in app logs.

```bash
# 1. Generate a fresh token manually (needs TOTP)
TOTP=$(oathtool --totp -b "$DHAN_TOTP_SECRET")
curl -X POST "https://auth.dhan.co/app/generateAccessToken?dhanClientId=$CID&pin=$PIN&totp=$TOTP"

# 2. Update SSM parameter
aws ssm put-parameter \
  --region ap-south-1 \
  --name /tickvault/prod/dhan/access-token \
  --type SecureString \
  --value "$NEW_TOKEN" --overwrite

# 3. Signal the app to reload
systemctl restart tickvault
```

---

## §7. Rate-limited by Dhan

**Symptom:** 805 or 904 errors from Dhan. App logs show `DH-904 rate limit`.

**Automatic handling:** the app already backs off exponentially (10s,
20s, 40s, 80s) and the backfill worker has a 5/sec governor rate limiter
(S5-A3). If you're seeing 805 despite that, something is wrong — check:

```bash
journalctl -u tickvault --since '10 minutes ago' | grep -E 'DH-904|805'
```

If 805 persists:
1. **Stop all requests for 60 seconds** (Dhan's mandate after 805)
2. **Halt the app**: `systemctl stop tickvault`
3. **Wait 60 seconds**: `sleep 60`
4. **Audit connection count**: `GET /v2/ip/getIP` should show 0 active connections
5. **Restart**: `systemctl start tickvault`

---

## §8. Spill disk full

**Symptom:** Telegram alert from `tv-prod-spill-dir-free-low` or
`tv-prod-disk-used-high`.

**Never delete a spill or frame-log file by hand, and never copy-then-delete
one.** Those files hold rows that are not in the database yet. The app replays
them when the database answers, uploads its own copies, and frees disk by
itself, only for data it has verified in S3. (Until 24 Dec 2026 this section
had a loop that deleted files without checking the upload.)

```bash
# 1. What is full, and what is using it (read-only)
df -h /opt/tickvault/data
du -xsh /opt/tickvault/data/* | sort -h | tail
ls -lh /opt/tickvault/data/spill/ticks /opt/tickvault/data/spill/depth

# 2. Is the database taking rows? Spill files drain only when it does.
docker ps | grep tv-questdb
curl -s 'http://127.0.0.1:9000/exec?query=select%20name,suspended%20from%20wal_tables()'
```

| What you see | What to do |
|---|---|
| Database down | §1. The files drain once it is back |
| A table shows `suspended = true` | `docs/error-runbooks/wal-suspension-error-codes.md` |
| Database fine, files old and not draining | The `TICK-SPILL-01` log line names the reason: `docs/error-runbooks/tick-spill-replay-error-codes.md` |
| Files written this hour | Normal while rows are being rescued. Depth files wait until after 15:45 IST |

---

## §9. Unexpected running instance

**Symptom:** Billing alert at 50% mid-month. `aws ec2 describe-instances`
shows the instance running at 02:00 IST (outside the schedule).

```bash
# 1. Force-stop
aws ec2 stop-instances --region ap-south-1 --instance-ids $INSTANCE_ID

# 2. Check which EventBridge rule failed
aws events describe-rule --region ap-south-1 --name tv-prod-daily-stop
# Expected: ScheduleExpression = cron(0 11 ? * MON-FRI *)  (16:30 IST)
# A stop can be held on purpose until 07:30 IST while the day's data is still
# going into the database. If this reads a time in the future, it is held:
aws ssm get-parameter --region ap-south-1 --name /tickvault/prod/drain-hold

# 3. Review CloudTrail for who started it
aws cloudtrail lookup-events \
  --region ap-south-1 \
  --lookup-attributes AttributeKey=EventName,AttributeValue=StartInstances \
  --start-time $(date -d '24 hours ago' -u +%Y-%m-%dT%H:%M:%SZ)
```

---

## §10. Dependabot CVE surge

**Symptom:** Repo header shows 10+ vulnerabilities.

1. Run the dep freshness scanner:
   ```bash
   bash .claude/hooks/dep-freshness-scanner.sh
   ```
2. If PATCH drifts: auto-bump in a PR (Option A nightly action does this).
3. If MINOR drifts: test manually, then commit.
4. If transitive CVE pulled by AWS SDK / third-party: add `[patch.crates-io]`
   override temporarily, open an upstream issue.

---

## §11. Emergency rollback

**Symptom:** Just deployed, the new binary is broken, need the previous
version back immediately.

```bash
# 1. SSH / SSM to the instance
aws ssm start-session --region ap-south-1 --target $INSTANCE_ID
sudo -i

# 2. Put the last build proven healthy back (binaries, config, systemd units)
#    and start it. Exit 87 = running, 88 = still starting, 1 = failed.
/var/lib/tickvault-deploy-backups/restore --restore-deploy; echo "exit $?"
```

A failed deploy already runs this by itself. By hand it is for a build that
passed the deploy and broke later: nothing watches for that after the deploy
ends. "Proven healthy" means the app was active for 15 minutes on exactly the
installed files when a later deploy started; without such a build the one
installed just before the last deploy is used, and the output says so.

If it exits 1, push a `v*.*.*` tag on the last good commit: the deploy
workflow accepts a tag on any commit already on `main`. The after-close run
ships the head of `main` again, so follow it with a revert commit.

The restore does not touch the source clone in `/opt/tickvault/repo`, the
compose `.env`, unit drop-ins or any stored data.

---

## §12. Root disk lost

**Symptom:** the instance will not boot, or the root volume is gone, detached
or unreadable. There is ONE disk: the database, the frame log and the app are
all on it. This is a rebuild, not a restart.

**Not rehearsed.** The steps come from the code and Terraform; nobody has run
them end to end since the October rebuild. Read all of them first.

### What survives and what is lost

| Data | Where the copy is | Lost |
|---|---|---|
| Finished days already archived | `s3://tv-prod-cold/questdb-partitions/<table>/<partition>.csv.gz` | Nothing |
| Raw packets of finished days | `s3://tv-prod-cold/raw-frames/<date>/` | Nothing already uploaded |
| **Today, during the session** | Nowhere yet: frame-log files upload after 15:45 IST, or in small batches when the disk is short | **Most or all of the day** |
| Rows not yet archived (up to the last few days) | The day's raw packets only | The rows, unless loaded by hand |
| Instrument files | `s3://tv-prod-cold/instrument-snapshots/<date>/` | Nothing |
| Tokens and secrets | AWS Parameter Store | Nothing |

### Steps

1. **Do not delete anything.** The volume is kept when an instance is
   terminated (`delete_on_termination = false`). In the EC2 console take a
   snapshot of it if it still exists, even damaged.
2. **Try the cheap fix first:** §5 (stop, then start). A damaged filesystem can
   be repaired by the `emergency-fs-recover` workflow in GitHub Actions.
3. **Rebuild the machine.** Terminate protection is on, on purpose: turn it off
   in the console, terminate the instance, then run the `terraform-apply`
   workflow. It creates a new instance with an empty disk and attaches the same
   fixed IP address.
4. **Check the address:** the new instance must show `13.234.145.177`. Never
   release that address; Dhan's order whitelist is tied to it and takes 7 days
   to change.
5. **Deploy the app:** AWS Control workflow, action `deploy`. The first start
   creates every table, with its keys.
6. **Check it runs:** AWS Control, action `status`, then watch Telegram. Live
   capture works from here without any old data.
7. **Old rows: load only what you need.** No tool in the repository loads the
   S3 copies back. One file can be loaded with the database's own CSV import,
   into the table the app already created. Do it after 16:30 IST, one file
   first, and compare the row count before loading more:

   ```bash
   aws s3 cp s3://tv-prod-cold/questdb-partitions/ticks/<partition>.csv.gz - \
     | gunzip > /tmp/part.csv
   wc -l /tmp/part.csv        # rows + 1 header line
   curl -F data=@/tmp/part.csv 'http://127.0.0.1:9000/imp?name=ticks&create=false&atomicity=abort'
   ```

   Untested here. The table must already exist: an import into a missing table
   creates one with the wrong time column and no key.

---

## General principles

1. **Telegram alerts fire before you notice** — trust the alert, not the
   absence of one. If you're seeing "QDB down" but tests show green,
   investigate the false-positive path.
2. **Check the disk before assuming data is lost.** The frame log and the
   spill files survive a crash or a kill and replay on the next start. A kill
   can still lose the last moments that were not yet on disk (up to about a
   second on a power cut).
3. **Static IP has a 7-day cooldown on modify.** Never destroy the
   Terraform EIP unless you have a 7-day plan.
4. **The kill switch is your friend.** `POST /v2/killswitch?killSwitchStatus=ACTIVATE`
   halts ALL trading for the day, even on successful reconnects. Use it
   any time you're unsure about OMS state.
5. **`systemctl stop tickvault` is safe.** The graceful shutdown handler
   closes the sockets, saves what is still in memory, and exits cleanly. Use it over `kill` or `pkill`.
