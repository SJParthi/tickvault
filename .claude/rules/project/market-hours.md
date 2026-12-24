---
paths:
  - "crates/core/src/pipeline/**/*.rs"
  - "crates/trading/**/*.rs"
  - "crates/core/src/instrument/**/*.rs"
  - "crates/app/src/main.rs"
  - "config/**/*.toml"
---

# Market Hours & Trading Rules

## Key Facts
- Timezone: ALWAYS Asia/Kolkata (IST)
- Data collection window: 9:00-16:00 IST
- Trading window: 9:15-15:29 IST
- NEVER submit orders at or after 15:30 IST
- 375 candles/day (9:15-15:30, 1-minute)
- Pre/post market data stored separately

## Implementation Rules
- ALL timestamps include IST alongside any UTC
- Market hour validation uses config values, NOT hardcoded times
- Holiday calendar checked before every trading day

## Deep Reference
Read `docs/standards/market-hours.md` ONLY when implementing time-dependent logic or SEBI compliance.

## 2026-07-17 Update — deploy market-hours guard: red block → GREEN deferred no-op (main-branch push runs only)

The 2026-06-03 deploy market-hours lock (operator verbatim: *"only between 9 am
till 3.45 pm it should not happen"* — the `guard_market_hours` job in
`.github/workflows/deploy-aws.yml`, 09:00–15:45 IST = 03:30–10:15 UTC Mon–Fri;
until today the lock had no dedicated rule file — it lived in the workflow
comment + the ratchet `crates/common/tests/aws_infra_wiring.rs::test_deploy_aws_workflow_has_market_hours_guard`;
this note is now its rule-file home) changes FAILURE MODE, not substance:

- **The lock's substance is UNCHANGED:** nothing deploys inside the window
  without the explicit `workflow_dispatch` + `confirm_market_hours=yes`
  override. The deferred path deploys NOTHING (the Deploy-to-EC2 job is
  skipped via the guard's new `deploy_allowed` output).
- **What changed:** an in-window run for a BRANCH PUSH TO MAIN (a merge) now
  exits the guard GREEN as a deferred no-op (`deploy_allowed=false`
  + a `::notice::` naming the deferred SHA) instead of `exit 1` red. An
  in-window `workflow_dispatch` WITHOUT the override keeps the loud red
  `exit 1` — an explicit human/dispatcher action gets honest failure feedback.
- **Honest scope — the green defer covers MAIN-BRANCH PUSH runs only.** Three
  residual RED shapes remain by design: (i) an in-window catchup DISPATCH
  after a bot merge still exits 1 red (coverage still lands via the 15:46 IST
  after-close cron); (ii) the swap-time re-gate (`market_hours_swap_abort`)
  still reds a run whose build crosses 09:00 IST; (iii) in-window TAG pushes
  (`v*.*.*`) still block red — deliberately, BECAUSE the after-close cron
  compares/dispatches main HEAD only, so a green tag deferral (possibly on a
  non-HEAD commit) would be a silent never-deploy.
- **Authority:** the operator's zero-touch mandate (relayed via the
  coordinator session 2026-07-17). The failure it fixes: every market-hours
  merge produced a red push-triggered deploy run, and `postmerge-catchup.yml`
  counts ANY run (any color) as coverage for the SHA — so prod ran stale code
  until someone manually dispatched. The deferred green run is provably picked
  up by `deploy-aws-after-close.yml`'s 15:46 IST cron: its compare accepts as
  "last deployed" only runs whose B9 "Record deployed binary git SHA" step
  actually executed, and the skipped deploy job leaves that step `skipped`.
- **Division of authority (do NOT "fix" postmerge-catchup back):**
  `postmerge-catchup.yml` backfills RUN EXISTENCE only — its any-status probe
  is deliberate (it prevents 30-min re-dispatch storms and covers the
  out-of-window bot-merge delivery case). The DEPLOYMENT authority is
  `deploy-aws-after-close.yml`'s compare step: it walks the GitHub API's
  recent successful deploy-aws runs on main and accepts a run as the last
  REAL deploy only if its B9 "Record deployed binary git SHA" step (the one
  that stamps `/tickvault/prod/deploy/binary-git-sha`) has
  `conclusion == "success"` — a green deferred run (deploy job skipped, B9
  never executed) is ignored, so the 15:46 IST cron redeploys main HEAD. It
  is therefore immune to green-but-not-deployed runs, and a green deferred
  run counting as "covered" in catchup is correct, not masking. Independent
  ground-truth backstop: the deploy-watchdog Lambda's `binary_is_stale`
  check (handler.py) separately compares the SSM param
  `/tickvault/prod/deploy/binary-git-sha` — written only after a
  verified-healthy binary swap — against main HEAD on the box-start firing
  and publishes `tv_binary_main_sha_mismatch`, which the 24h
  `tv-<env>-binary-sha-stale` alarm pages on — so even a cron-miss on a
  deferred SHA surfaces within a day.
- **Immediate in-window delivery** remains available ONLY via the loud
  `workflow_dispatch` with `confirm_market_hours=yes` — kept by design.

## 2026-10-30 Update — a calendar Muhurat date is a no-deploy day

Owner: "go ahead and fix the muhurat risk dude" (record: `daily-universe-scope-expansion-2026-05-27.md` Quote 49). The deploy band above is Monday to Friday; the 2026-11-08 Muhurat session is a Sunday. Every workflow market-hours guard now also refuses the whole IST date listed under `[[trading.muhurat_trading_dates]]` in `config/base.toml` (same overrides), and the failed-deploy auto-stop leaves the box running that day. Ratchet: `crates/common/tests/muhurat_workflow_freeze_guard.rs`.

## 2026-12-24 Update — the after-close deploy waits for 15:52 IST; no install from 08:40 IST

Merged code could wait days: an automatic deploy was only possible if GitHub started a scheduled run between 15:52 and about 16:17 IST, and GitHub was starting them 5 to 9 hours late. The substance of the lock is unchanged (nothing installs in session without `confirm_market_hours=yes`; the 15:46 IST cron named above is 15:53 IST since 2026-12-08). What changed:

- **`deploy-aws-after-close.yml` waits.** A scheduled run that starts from 10:30 IST on a trading day sleeps until 15:35 IST, reads main again and dispatches. Its slots cover every start delay up to 10 hours.
- **The last 22 minutes of the band wait instead of refusing.** The market-hours guard of `deploy-aws.yml` and `terraform-apply.yml` holds a run that reaches it between 15:30 and 15:52 IST until 15:52, so the build is already done when the band ends. The override never waits; a Muhurat date is still refused whole.
- **The app deploy follows Terraform.** When main carries an unapplied Terraform or Lambda commit, the after-close job starts `terraform-apply.yml` (at most once), polls up to 36 minutes, then dispatches the app. It used to stop after starting Terraform.
- **One commit is built once.** The build job keeps the three binaries under the exact commit, so a later run for that commit only installs.
- **An automatic deploy that finds the server stopped is red** ("NOT INSTALLED"), still with no Telegram message. A merge pushed off hours stays green.
- **Installs stop at 08:40 IST, not 09:00** (both the guard and the swap-time re-gate): a swap that starts at 08:59 restarts the app after 09:00. Residual shape (ii) above therefore reads 08:40 IST.
- **A failed deploy never stops the app from 08:00 to 15:52 IST** (was from 09:00): one that failed at 08:35 stopped the app and nothing started it before the open.
- **Honest limit:** if GitHub drops every slot of a day, that day is missed. Only an AWS-side trigger closes that, and the deploy watchdog cannot start a deploy until its GitHub credential exists (owner decision).

Ratchet: `crates/common/tests/aws_deploy_safety_guard.rs` runs the real workflow steps on a fake clock.
