# Dual-Instance Lock Hardening — Always-On + Lock-Before-Mint (Operator Lock 2026-07-04)

> **Authority:** CLAUDE.md > `operator-charter-forever.md` §C/§F > this file >
> `wave-4-error-codes.md` (RESILIENCE-01 stub) > defaults.
> **Scope:** PERMANENT. Every boot path, every PR, every future Claude/Cowork session.
> **Operator-locked:** 2026-07-04 — operator approved "go" (this session) after the
> local-vs-AWS coexistence audit.
> **Companion code:** `crates/app/src/main.rs` (`start_dhan_lane` Step 6a-prime,
> `FORCE_INSTANCE_TAKEOVER_FLAG`), `crates/core/src/instance_lock.rs`
> (`try_acquire_instance_lock`, `force_takeover_instance_lock`,
> `spawn_instance_lock_heartbeat` held-flag), `crates/core/src/auth/token_manager.rs`
> (`mint_refused_by_instance_lock` tripwire),
> `crates/common/src/error_code.rs::ErrorCode::{Resilience01DualInstanceDetected,
> Resilience03MintRefusedLockNotHeld}`.
> **Cross-ref:** `crates/common/tests/error_code_rule_file_crossref.rs` requires this
> file to mention every `Resilience03*` variant verbatim — `RESILIENCE-03` and
> `Resilience03MintRefusedLockNotHeld` appear below.
> **Auto-load trigger:** Always loaded (path is in `.claude/rules/project/`).

---

## §0. The incident class this closes (coexistence audit 2026-07-04, Verified)

A default local Mac boot (`feeds.dhan_enabled=true`, env defaults to `prod`, no
local token cache) TOTP-mints a fresh Dhan JWT from the SAME `/tickvault/prod`
SSM credentials the AWS box uses. Dhan enforces **one active token at a time**
(`authentication.md` rule 5), so the local mint INVALIDATES the AWS box's JWT;
the AWS renewal then fails (`RenewToken` only renews ACTIVE tokens), falls back
to `generateAccessToken`, re-mints, kills the LOCAL token → a cross-host mint
ping-pong (each mint throttled by Dhan's ~125s cooldown). The RESILIENCE-01
dual-instance SSM lock that should prevent this had two fatal gaps:

1. **Mode-gated OFF** — `if trading_mode.is_live()` while BOTH prod and local
   run `mode = "sandbox"` → the lock NEVER ran anywhere.
2. **Ordered AFTER the mint** — Step 6a-prime ran after Step 6 auth, so the
   damage (token invalidation) preceded the check.

## §1. The rule (one line)

**Every Dhan-enabled boot (sandbox/dry-run INCLUDED) acquires the SSM
dual-instance lock BEFORE the Step 6 token mint; a losing peer halts with
RESILIENCE-01 before it can touch Dhan auth, and any mint attempted after lock
loss is refused fail-closed with RESILIENCE-03.**

## §2. The contract (mechanical)

| Element | Locked behaviour |
|---|---|
| Gating | The lock runs whenever the Dhan lane runs (`feeds.dhan_enabled == true`). NO trading-mode gate — sandbox burns the same shared JWT. |
| Ordering | Step 6a-prime (lock) runs BETWEEN Step 5.5 (IP verify) and Step 6 (auth/mint). The lock needs only an AWS SSM client — never a Dhan token. Ratchet: `secret_manager.rs::test_instance_lock_acquired_before_token_mint`. |
| AlreadyHeld (fresh peer) | HALT, RESILIENCE-01 `error!` + `DualInstanceDetected` Telegram — unchanged semantics, now pre-mint. |
| SSM transport error | Bounded 3-attempt / exponential (2s, 4s) retry — the SAME budget as the Step 6 SSM credential fetch — then HALT fail-closed (cannot prove there is no peer). This surfaces an SSM outage one step earlier than Step 6 would; it does not add a new boot-failure class. |
| Crashed holder | 90s TTL auto-clears via the stale-takeover path in `try_acquire_instance_lock` (`LockValue::is_stale`) — no flag needed. Ratchet: `instance_lock.rs::test_crashed_holder_stale_after_ttl_is_takeover_eligible`. |
| Escape hatch | `--force-instance-takeover` CLI flag → `force_takeover_instance_lock` overwrites the lock with a LOUD `error!` audit line naming the displaced holder — CloudWatch-logged; **NOT independently paged today** (2026-07-06 truth-sync: RESILIENCE-01/03 have no log-filter alarm; adding one is a single `error_code_alerts` map entry in `deploy/aws/terraform/error-code-alarms.tf` — flagged follow-up). Wedged/corrupt-lock use only; never routine. |
| Mint tripwire (RESILIENCE-03) | `TokenManager` carries `instance_lock_held: Option<Arc<AtomicBool>>`. `acquire_token` (the `generateAccessToken` MINT path only — `RenewToken` is untouched) refuses fail-closed BEFORE TOTP/network when the flag reads `false` (heartbeat lost the lock, or shutdown released it), emitting `ErrorCode::Resilience03MintRefusedLockNotHeld` + Telegram. The refusal classifies as a permanent auth error so retry loops fail fast. |
| Always-on ratchet | `secret_manager.rs::test_instance_lock_not_gated_on_live_mode` pins the `LOCK BEFORE MINT` marker + absence of the `is_live()` gate + the tripwire flag wiring. |

## §3. RESILIENCE-03 — token mint refused, instance lock not held

**Severity:** Critical. **Auto-triage safe:** No (Critical is never auto-actioned).

**Trigger:** `TokenManager::acquire_token` was invoked (boot mint retry, deferred
re-auth, or the renewal `renew_with_fallback` fallback) while the
`instance_lock_held` flag read `false` — a peer instance took the lock (heartbeat
`renew → Ok(false)`) or shutdown released it. The mint is refused with ZERO
external side effects (checked before TOTP generation and any HTTP call).

**Triage:**
1. `mcp__tickvault-logs__tail_errors` — find `RESILIENCE-03`; it is always paired
   with the preceding RESILIENCE-01 "instance lock lost" heartbeat line naming
   the event.
2. Decide which instance should own the Dhan session. The one holding the SSM
   lock (`/tickvault/<env>/instance-lock`) is the legitimate owner; the refusing
   process should be shut down (its feed will degrade — that is the fail-closed
   design, better than killing the owner's token).
3. If the refusing process MUST win: stop the peer, or restart with
   `--force-instance-takeover` (audited overwrite).
   **⚠ CORRECTED 2026-12-24:** that flag does nothing. No code parses it and
   `force_takeover_instance_lock` has no caller. The step that works, also for
   a corrupt lock value (`"instance-lock SSM value is not valid JSON"`): stop
   the peer, confirm no other process runs, delete the parameter with
   `aws ssm delete-parameter --name /tickvault/<env>/instance-lock`, then
   restart. The "Escape hatch" row of §2 and the "Not changed" line of §3.6
   describe the same unwired flag.

**Honest envelope:** the tripwire covers every mint issued through a
`TokenManager` constructed with the flag (the slow-boot lane). The FAST
crash-recovery boot arm holds no lock today (it never mints at boot — cached
token; mints only on rare client_id-mismatch / renewal-fallback paths) and
passes `None` — a documented residual gap pending an operator decision on
mid-market halt semantics for that arm. The stale-takeover race window (two
boots both observing a stale lock) is bounded by one 30s heartbeat: the loser's
ownership check flips its flag false within one beat. The lock protects the
Dhan session; it does not gate the Groww feed (independent token architecture
per `groww-shared-token-minter-2026-07-02.md`).

**2026-07-04 addendum (Session-B fix plan, operator go 2026-07-04):** the
Groww scale FLEET now has ITS OWN dual-instance SSM lock —
`/tickvault/<env>/instance-lock-groww-scale` (outside the banned `groww/*`
namespace), reusing this file's `instance_lock.rs` machinery via the
named-lock knob (`compute_named_lock_path` / `try_acquire_named_lock` /
`spawn_named_lock_heartbeat`). It closes the residual this section left
open for scale-test boots (`dhan_enabled=false` → this Dhan lock never
runs): a peer fleet is refused fail-closed with `GROWW-SCALE-05` and the
boot degrades to the single-connection Groww path. The Dhan lock path,
semantics, and log text are byte-identical (ratchet:
`test_named_lock_path_dhan_name_matches_legacy_path`). Runbook:
`groww-scale-error-codes.md` §4b.

## §3.5. 2026-07-13 addendum — the Dhan REST-only stack supersedes the lane's HALT-on-AlreadyHeld (Phase A)

**Operator authorization:** the 2026-07-13 directive retiring the Dhan live WS
lane — *"now remove this entire Dhan live websocket feed instruments
subscription even entire live websocket feed itself... As of now only Groww
and Dhan historical api pull as we discussed last night along with option
chain."* With `dhan_enabled = false` the lane (and its §2 Step 6a-prime HALT)
never runs; the retained Dhan REST surface is brought up by
`crates/app/src/dhan_rest_stack.rs`, whose lock semantics supersede the HALT
**for this path only** (the lane's §2 contract is untouched for a config-ON
boot):

- **AlreadyHeld → bounded patience, then PARK (never seize, never lurk):**
  holder machine identity is not reliably comparable (`local:` host_ids off
  EC2; since 2026-12-24 the AWS box labels itself with its instance id, for
  the operator to read, and no code compares it), so ALL
  AlreadyHeld gets a bounded patience window
  (`DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS` = 300s of cumulative backoff,
  ≥3× the 90s TTL — our own previous process's stale entry from a
  deploy/daily-restart clears inside it and the stack acquires). A holder
  that SURVIVES the window has a live heartbeat = a genuine peer: ONE
  `DualInstanceDetected` page (TTL-deferred so a quick restart never pages
  against its own stale entry) + the stack **PARKS permanently** — no
  further SSM polling, so it can structurally never steal the peer's lock
  via the 90s stale-takeover the moment that peer restarts. Restart is the
  only retry; the process keeps running Groww + shared infra.
  **2026-10-26 (audit L3):** the park above is UNCHANGED. A fix that made
  the stack re-try every 60 s after the patience was written and NOT
  applied: it would let a second box take the lock the moment the owner
  restarts, which is what this park prevents, and changing it needs the
  owner's dated quote here first. What did change: the live lane no longer
  returns for the rest of the process when the token manager is missing or
  the lock flag reads not held; it waits (5 s doubling to 60 s, one
  RESILIENCE-01 line per episode, `wait_for_dial_preconditions`) and never
  dials before both hold.
  **2026-12-25:** the looks inside the patience window changed, the page and
  the park did not. The lock is looked at every 5 s for the first 105 s (its
  lifetime plus 15 s), then at 150 s (the page), then the stack parks at 300 s.
  Before, the 10/20/40/80 s ladder could sleep up to 80 s past the expiry of a
  crashed process's entry, with every socket closed.
- **SSM transport errors** (`stage = "ssm_transport"`, distinct from the
  AlreadyHeld `stage = "already_held"` arms) retry with bounded exponential
  backoff FOREVER in the background — never blocking the Groww feed
  (fail-closed: an SSM outage proves nothing about peers, so no mint until
  the lock is held).
- **Lock-before-mint is UNCHANGED:** the token phase is unreachable until
  the lock is `Acquired`; the heartbeat + `instance_lock_held`
  RESILIENCE-03 tripwire wiring is byte-identical to the lane's.

## §3.6. 2026-10-01 (R7) — every lock write is read back; a box without the lock stops dialling

**Why.** SSM `PutParameter` is not conditional. The atomic claim
(`overwrite=false`) is safe, but the two other writes were check-then-write:
the stale TAKEOVER (two booting peers that read the same stale value both
returned `Acquired`) and the 30 s RENEWAL. And a process whose renewal said
"lost" only refused the token mint: its sockets kept reconnecting, which on
Dhan is a 805 eviction war between two boxes and an account-block risk.

**What changed.**

| Path | Behaviour |
|---|---|
| Renewal | Read (with version) → ownership check → put (returns its version) → read back. Classified by `classify_write`: **held** → renewed; **held after contention** (put version ≠ read version + 1, our value still stored) → renewed, plus `tv_instance_lock_contention_total{stage="renew"}` and a RESILIENCE-01 `error!` with `stage = "renew_contention"`; **lost** (a foreign host or newer version read back, or the parameter deleted) → the existing lock-lost path (flag false, RESILIENCE-01, heartbeat exits); **inconclusive** (versions absent or non-increasing, or a read-back older than our put) → `Err` "read-back inconclusive", the existing WARN-and-retry path — never reported as held. |
| Stale takeover | Put → if our own get→put window exceeded `INSTANCE_LOCK_TAKEOVER_MAX_WINDOW_SECS` (5) the write is not trusted → wait `INSTANCE_LOCK_TAKEOVER_SETTLE_SECS` (10) → read back → classify. **held** → `Acquired`; **held after contention** → `Acquired` plus `tv_instance_lock_contention_total{stage="takeover"}` and RESILIENCE-01 `stage = "takeover_contention"`; **lost** → `AlreadyHeld{holder: <host read back>}` (`warn!`, `stage = "takeover_lost"`); **inconclusive** → `Err` (`warn!`, `stage = "takeover_unverified"`), so the boot loop takes its transport retry, which spends no patience and sends no dual-instance page; the next attempt finds this process's own value and re-verifies it instead of reading it as a peer. A lost takeover falls into the boot loop's existing AlreadyHeld retry. A read-back that fails is an `Err` (the boot loop's transport retry), never `Acquired`. |
| Every socket dial | Each feed socket's sink carries the process's lock-held flag. While it reads false, the connection does NOT dial (first dial, reconnect, 807 re-dial, rotate, ghost redial alike): `tv_instance_lock_dial_refused_total` +1, one `DialFailed` audit row with reason `instance_lock_not_held`, and one RESILIENCE-01 `error!` with `stage = "dial_refused"` — once per refusal episode per socket, not per poll — then re-checks every `DIAL_PERMIT_POLL_MS` (5 s). The refusal is not a dial failure to the supervisor: no backoff, flap or park budget is spent. **Live sockets are never closed** — closing loses ticks for certain; leaving them only risks Dhan evicting them when the lock owner dials. Depth-account sockets are gated too (same process, same lock). |

Not changed: the `--force-instance-takeover` hatch (unconditional by design);
the boot loop; no new Telegram page or alarm — RESILIENCE-01 has no
`error_code_alerts` entry and both new counters are log-sink only (not in the
CloudWatch metric allowlist), so nothing pages on them.

**Operator action on `renew_contention` / `takeover_contention` /
`dial_refused`:** another process is writing the lock parameter. Find it
(`aws ssm get-parameter-history` on the lock path names every writer's
`host_id`: since 2026-12-24 the AWS box starts with its instance id, `i-…`,
and any other machine with `local`) and stop it. A process whose renewal read "lost" never re-takes
the lock in-process (its heartbeat exits), so its refused sockets stay down
until it is RESTARTED — restart it once the other process is stopped. The
dial gate itself re-checks every 5 s, so it would resume on its own if the
flag were ever set again.

**Honest limit (Limitation — this NARROWS the race, it does not close it).**

- **No fencing token.** SSM has no compare-and-swap; the settle relies on
  timing. A put whose server-side commit lands later than the client saw
  (a timeout followed by a late commit) breaks the timing assumption.
- **Renewal does not settle.** If a peer's takeover put lands after our
  renewal read-back, both processes believe they hold the lock for up to one
  heartbeat (30 s), until our next renewal reads the foreign host. That
  needs our renewals to have already failed for ~90 s (otherwise no peer
  sees the lock stale). Closing it needs a self-fence on renewal staleness
  (stop dialling after two consecutive renewal failures), which delays a
  re-dial during an SSM outage — an operator trade-off, not taken here.
  **⚠ CORRECTED 2026-12-24:** renewal now settles. `renew_lock_at_path` waits
  the same 10 s between its put and its read-back as a takeover does, and
  does not trust a write whose read-to-put window was over 5 s. The process
  also stops itself at the 90 s TTL (`stage = "renew_lapsed"`).
- **Read-after-write consistency of `GetParameter` is Unknown** (not
  documented as strong). A read-back older than our own put is classified
  inconclusive and retried, never treated as held.
- **The own-host reclaim is not implemented.** An unverified takeover leaves
  our own value stored, and the next boot attempt reads it as a fresh foreign
  holder until the 90 s TTL lapses; the boot loop's patience
  (`DHAN_REST_STACK_ALREADYHELD_PATIENCE_SECS`, 300 s) absorbs that.
  **⚠ CORRECTED 2026-12-24:** it is implemented. A fresh value carrying this
  process's own host id is rewritten and read back again, not read as a peer.
- **A refused socket is not closed**, so a box that lost the lock keeps the
  sockets it already had until Dhan evicts them; an evicted socket is then
  not re-dialled.

**⚠ CHANGED 2026-10-11 (audit SUP-9) — renewal failures are counted and
escalated.** The "WARN-and-retry path" in the Renewal row above was a bare
`warn!` with no code and no count, and the renewal had no timeout of its own,
so a hung SSM call logged nothing at all. Now each renewal runs under a 20 s
local timeout (`INSTANCE_LOCK_RENEW_TIMEOUT_SECS`, below the 30 s heartbeat);
an error or a timeout is counted on `tv_instance_lock_renew_failed_total{reason
= "error" | "timeout"}` and the gauge `tv_instance_lock_renew_consecutive_failures`
(local Prometheus only, no CloudWatch name) and logged as a coded RESILIENCE-01
`warn!` (`stage = "renew_failed"`). The second failure in a row
(`INSTANCE_LOCK_RENEW_FAILURES_BEFORE_ERROR`; 2 × 30 s + 20 s = 80 s, before the
90 s TTL) logs ONE RESILIENCE-01 `error!` with `stage = "renew_failing"` per
failure episode (log sink only, no page: RESILIENCE-01 has no
`error_code_alerts` entry). The next success logs `stage = "renew_recovered"`
at INFO and re-arms it. **The self-fence is still not taken:** a failing
renewal leaves the lock-held flag set, so dialling and minting continue, as
the "Renewal does not settle" limit above records.

**Operator action on `renew_failing`:** the box cannot reach SSM. If it
persists past 90 s, a booting peer could take the lock over; check that no
second process is starting, and check the box's network path to SSM.

**⚠ CORRECTED 2026-10-11 (review of SUP-9) — four things the block above
did not say.**
- **These lines are not a dual-instance detection.** They reuse the
  RESILIENCE-01 code for SSM reachability: the lock is still held and no peer
  has been seen. Do NOT stop an instance on a `renew_failing` line alone (the
  generic RESILIENCE-01 triage text says to; it is written for a real
  detection). Their `severity` field now reads `high`, not the code's
  `critical`.
- **The feed scoreboard no longer counts them as dual-instance evidence.**
  Before this, any RESILIENCE-01 line in a day's `errors.jsonl` made the blame
  classifier call every 805 of that day `dual_instance` (ours) instead of
  `rate_limit_805` (the broker), so two plain SSM timeouts mis-blamed the whole
  day. Lines with `stage` = `ssm_transport`, `renew_failed`, `renew_failing`,
  `renew_lapsed`, `release_at_shutdown_incomplete`,
  `release_at_shutdown_skipped` or `release_at_shutdown_failed` are now
  skipped there;
  every other RESILIENCE-01 line still counts.
- **The 90 s moment now has its own line.** Once the time since the last
  successful renewal started reaches the 90 s TTL, one more RESILIENCE-01
  `error!` with `stage = "renew_lapsed"` is logged per failure episode (log
  sink only, no page). It is judged on time, not on the failure count, so late
  heartbeat ticks cannot hide it. From that line on, a booting peer may take
  the lock over.
- **The headroom was smaller than stated.** Two timed-out renewals end at
  +80 s, 10 s before the TTL, and the third starts at +90 s, the TTL boundary
  itself; "two missed renewals leave 30 s" holds only for instant failures.
  The log line now carries the whole error chain (the SDK cause, not only the
  outer context).

**⚠ CORRECTED 2026-12-24 — what §3.6 says about renewal is no longer what the
code does.** Wave-12 added the 10 s settle to every renewal, the re-check of a
process's own earlier write, and a self-stop 90 s after the last good renewal,
and this section was not updated (it still said "the self-fence is still not
taken"). The self-stop on an outage is removed by the owner's decision of
2026-12-24; the current behaviour is the last section of this file. The coded
`renew_failed` warnings are gone too: retries log uncoded.
Three more changes the same day:
- **The wait after an outage is shorter.** While SSM does not answer, the
  acquire loop retries at least every 30 s (`DHAN_REST_STACK_SSM_RETRY_CAP_SECS`;
  the shared ladder went up to 300 s). A lock held by a peer keeps the 300 s
  park (its waits before the park changed 2026-12-25, see §3.5).
- **A slow renewal that landed counts as landed.** A renewal whose own
  read-to-put window is over 5 s, but whose write is read back after the 10 s
  settle as ours at the version right after the one it read, is a good
  renewal, not a failure. It is counted on `tv_instance_lock_renew_slow_total` (local
  `/metrics` only) and logged as a coded `warn!` (`stage = "renew_slow"`). Any
  other slow renewal still fails as inconclusive.
- **A clean stop no longer waits behind a renewal's settle.** The stop ends
  the 10 s settle early, so the release fits the 3 s budget. A put already
  sent is always awaited first, because a late one could overwrite the next
  process's lock.

## §4. What a PR that violates this lock looks like (REJECT)

- Re-introduces a trading-mode (`is_live()`) or any other gate that can skip the
  dual-instance lock on a Dhan-enabled boot.
- Moves the lock acquisition back AFTER `TokenManager::initialize` (mint-before-lock).
- Removes the RESILIENCE-03 tripwire from `acquire_token`, gates `RenewToken`
  with it (renewing our own active token harms no peer — gating it adds risk),
  or converts the refusal to a silent skip / `warn!`.
- Removes the bounded SSM retry AND the fail-closed HALT (either direction:
  unbounded retry blocks Monday boot forever; proceeding on SSM error breaks
  fail-closed).
- Makes `--force-instance-takeover` silent (drops the audit `error!`), or makes
  takeover automatic without the flag for a NON-stale lock.
- Deletes/weakens the ratchets: `test_instance_lock_acquired_before_token_mint`,
  `test_instance_lock_not_gated_on_live_mode`,
  `test_instance_lock_boot_gate_and_heartbeat_are_wired_together`,
  `test_crashed_holder_stale_after_ttl_is_takeover_eligible`, the
  `mint_refused_by_instance_lock` tests.

Any such PR MUST be rejected in review even if the operator approves verbally —
the operator must update this rule file FIRST with a dated quote.

## §5. Auto-driver / Insta-reel explanation

> Sir, the juice shop has ONE fridge key (the Dhan token), and cutting a new key
> DESTROYS the old one. Before today, two shop boys (the AWS shop and the home
> laptop) could each walk in and cut a key — the second boy's fresh key silently
> broke the first boy's key mid-day. Now there is a name-board at the door: the
> FIRST boy hangs his name up (the lock) BEFORE touching the key-cutting machine;
> the second boy sees the name and turns around without cutting anything. If a
> boy vanishes (crash), his name fades in 90 seconds by itself. If the name-board
> jams, the owner can override it with a special written order — and that
> override rings the alarm bell so everyone knows. And even if a boy somehow
> reaches the machine after losing his name from the board, the machine itself
> refuses to cut (the RESILIENCE-03 tripwire).

## §6. Trigger / auto-load

Always loaded. Reinforced on any session editing:
- `crates/core/src/instance_lock.rs`
- `crates/core/src/auth/token_manager.rs` (mint path)
- `crates/app/src/main.rs` (Step 6 / Step 6a-prime)
- `crates/common/src/error_code.rs` (any `Resilience03*` variant)
- Any file containing `RESILIENCE-03`, `Resilience03MintRefusedLockNotHeld`,
  `mint_refused_by_instance_lock`, `force_takeover_instance_lock`,
  `--force-instance-takeover`, or `instance_lock_held`

## 2026-12-24 — a short AWS outage must not stop a healthy capture

Owner, 2026-12-24 (~15:03 IST), asked with a table of three decisions ending "Do you say yes to all three?", answered: "Yes to all three". The row read: "Keep recording prices when a small Amazon service (SSM) has a short outage", because "Today that outage can switch off a healthy price feed".

| Situation | What happens |
|---|---|
| Parameter Store cannot be reached, throttles or times out while THIS process already holds the lock | capture continues; the lock keeps retrying; one coded line per episode |
| Parameter Store answers and names ANOTHER live holder | unchanged: this process stops, at once |
| Unreachable at first start, with no proof this process ever held the lock | unchanged: no dial until the lock is taken |
| Back after an outage | the holder is read and compared before anything is written |

**How it works (code, same day).**

- **While holding.** An error or a timeout never clears the held flag. The
  heartbeat retries every 5 s (`INSTANCE_LOCK_FAST_RETRY_SECS`) for as long as
  the outage lasts, so open sockets stay open, a dropped socket is dialled
  again, and the token can still be renewed. There is no deadline: a process
  frozen for minutes also asks Parameter Store before anything else.
- **What you see.** One RESILIENCE-01 `error!`, `stage = "renew_failing"`, at
  the second failure in a row; uncoded `renew_failed` warnings at powers of two
  and once past 90 s; every failure counted on
  `tv_instance_lock_renew_failed_total{reason}` and
  `tv_instance_lock_renew_consecutive_failures` (local `/metrics` only); then
  `stage = "renew_recovered"` with the attempts and `unrenewed_secs`. No page,
  no alarm. A single failed attempt that recovers is a warning and a count, not
  a coded line.
- **When it answers.** Every renewal starts with a read. Our own value is
  renewed. Another holder, a missing value or an unreadable one stops the
  process on that read, with nothing written. A slow read-back that names
  another holder now also stops it, whatever version it carries (it used to be
  retried), and our own earlier write landing late no longer reads as a loss.
  Nothing is written on a read older than 5 s (a slow answer, or a process
  frozen in between): it reads again.
- **A version gap right after a failed attempt is not a second process.** Our
  own unanswered write is the likely cause, so it logs an uncoded warning
  (`stage = "renew_version_gap"`). The same gap with no failure before it is
  still the coded `renew_contention`.
- **Permission refusals are not an outage.** `AccessDenied`,
  `UnrecognizedClient` and `InvalidClientTokenId` are answers. The earlier rule
  stands for them: 90 s of nothing else stops the process
  (`stage = "renew_lapsed"`; check the instance role). The owner's decision
  covers "cannot be reached, throttles or times out" only.
- **A restart during an outage.** The new process has no proof it held the
  lock, so it opens no socket. It tries again after 10 s, 20 s, then every 30 s
  (`DHAN_REST_STACK_SSM_RETRY_CAP_SECS`, was up to 300 s). A claim that is
  rejected while the holder cannot be read is now retried as an outage; before,
  it counted as another holder and could park the feed for the whole day.
- **Clock change.** Renewal compares the holder, never the time, so a clock
  step does not end it. At start, our own value dated in our future is checked
  again; another holder's is still refused.

**Limits.** If only THIS server cannot reach Parameter Store while a second one
can, the second one may take the lock after 90 s; this process keeps capturing
until it can read again, then stops. After a restart in an outage, prices are missed until Parameter
Store answers, plus up to 30 s for the retry, 10 s to confirm, the token step
and up to 60 s for the feed's own re-check. The Telegram settings are read from
Parameter Store even earlier in the start, and that step still refuses to boot
without them (not changed here). In a full outage systemd restarts the app; past
5 restarts in an hour the unit is `failed`, and the 15-minute autopilot
(08:30-16:30 IST, Mon-Fri) starts it again. A stop during an outage usually
cannot delete the lock inside its 3 s, so the next start waits out the 90 s.

Limit, stated plainly: while Parameter Store is unreachable, two servers cannot see each other. Only one server exists, and the second one could not take the lock either, because taking it needs the same service.

REJECT: continuing after a read that names another holder; dialling at a first start without the lock; a silent outage; removing the lock.
