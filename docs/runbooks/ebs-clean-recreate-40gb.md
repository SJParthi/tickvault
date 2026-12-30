# Clean-Recreate `tv-prod-app` Root EBS Volume (`150 GB -> 40 GB gp3`)

> **Authority:** Owner Quote 73 (2026-12-30, sub-₹2,500/mo stack — `t4g.large`, `40 GB gp3`, no Elastic IP).
> **Why recreate instead of resize:** AWS EBS `gp3` volumes grow online (`aws ec2 modify-volume`) but can **never** shrink in place. Shrinking from `150 GB` to `40 GB` requires replacing `aws_instance.tv_app`.
> **Estimated savings:** Dropping `110 GB` of `ap-south-1` `gp3` storage saves **`~$10/mo`** (`~₹920/mo` incl. 18% GST), bringing the steady-state stack under Quote 73's `₹2,500/mo` target (cost estimate, not a fixed AWS billing guarantee).
> **Hard timing lock:** **NEVER** run during market hours (**`08:40–15:52 IST` Mon–Fri**) or while the daily export is running (**`00:01 IST`** onward until that day's `DONE` marker lands).

---

## Summary of the 4 Traps (Read Before Running Anything)

| Trap | Where in Repo | What Bites You If Skipped | Mandatory Guard |
|---|---|---|---|
| **Trap D — Local State Loss** | `s3://tv-prod-cold`, `/opt/tickvault/data/` | Terminating the old box discards unarchived QuestDB rows, pending spill/hold/DLQ files, `trading-safety.state.json`, and unarchived SEBI audit tables | Verify S3 `DONE` + empty `/opt/tickvault/data/{spill,spill-hold,dlq}` + off-box backup **before** touching EC2 (Pre-flight) |
| **Trap A — Termination Protection** | `deploy/aws/terraform/main.tf:484` (`disable_api_termination = true`) | `terraform apply -replace=aws_instance.tv_app` fails with `OperationNotPermitted` | Disable termination protection via `aws ec2 modify-instance-attribute` first (Step 1) |
| **Trap C — Deferred First-Boot Compose** | `deploy/aws/terraform/user-data.sh.tftpl:245` (`docker compose up -d \|\| echo`) | Fresh box does not yet have SSM PG creds or `/opt/tickvault/bin/tickvault-host` (`TV_QDB_CPUSET=0-1`, `QDB_MEM_LIMIT=3g`), so first-boot compose skips/fails cleanly and QuestDB stays down until deploy | Immediately dispatch `deploy-aws.yml --ref main -f automatic_retry=false` after replace (Step 3) |
| **Trap B — Orphaned 150 GB Volume + Rollback Snapshot** | `deploy/aws/terraform/main.tf:499` (`delete_on_termination = false`) & `downsize-instance.yml` (`tv-delete-after=<YYYY-MM-DD>`) | Old `150 GB gp3` volume lingers in `available` billing **`~$13.68/mo`**, plus the temporary 150 GB `downsize-instance` rollback snapshot bills **`~$7.50/mo`** | Delete old volume and rollback snapshot **only after** verifying the new 40 GB box in Step 3 (Step 4) |

---

## Pre-Flight (Trap D — State Preservation, BEFORE Touching EC2)

Do **not** modify or terminate EC2 until every check below is green:

1. **Confirm safe maintenance window:** Current IST time is strictly outside **`08:40–15:52 IST` Mon–Fri** and no daily export (`00:01 IST` onward) is in flight.
2. **Record current instance & root volume IDs** (needed for Step 1 and Trap B cleanup in Step 4):
   ```bash
   OLD_ID=$(aws ec2 describe-instances --region ap-south-1 \
     --filters Name=tag:Name,Values=tv-prod-app Name=instance-state-name,Values=running,stopped \
     --query 'Reservations[0].Instances[0].InstanceId' --output text)
   OLD_VOL_ID=$(aws ec2 describe-instances --region ap-south-1 --instance-ids "$OLD_ID" \
     --query 'Reservations[0].Instances[0].BlockDeviceMappings[0].Ebs.VolumeId' --output text)
   echo "OLD_ID=$OLD_ID  OLD_VOL_ID=$OLD_VOL_ID"
   ```
3. **Verify S3 cold archive completeness (`s3://tv-prod-cold`):**
   Confirm every prior trading day (and today, if after market close + export) has a `DONE` marker for QuestDB partitions and raw WAL segments uploaded:
   ```bash
   DAY="YYYY-MM-DD" # latest completed trading day
   aws s3 ls "s3://tv-prod-cold/questdb-partitions/_daily/${DAY}/DONE" --region ap-south-1
   aws s3 ls "s3://tv-prod-cold/raw-frames/${DAY}/" --region ap-south-1 | tail -n 10
   ```
   Abort if `DONE` is missing for any trading day whose data only exists on the old 150 GB disk.
4. **Verify zero pending spill, held-spill, quarantine, or DLQ files on the live box** (via SSM Session Manager `aws ssm start-session --target "$OLD_ID"`):
   ```bash
   for d in /opt/tickvault/data/spill /opt/tickvault/data/spill-hold /opt/tickvault/data/dlq; do
     [ -d "$d" ] && find "$d" -type f -print
   done
   ```
   Output MUST be empty (covers `spill/` including `spill/audit` and `spill/ticks/quarantine`, held raw-only `.ilp` files in `spill-hold/`, and SEBI/CAS dead-letter records in `dlq/`). If any files remain, let `tickvault` finish replaying/archiving them or copy them off-box to `s3://tv-prod-cold/pre-recreate-backup/` before proceeding.
5. **Back up local state and any unarchived SEBI audit tables off-box:**
   `WorkingDirectory=/opt/tickvault` resolves `DEFAULT_SAFETY_STATE_PATH` (`data/state/trading-safety.state.json`) to `/opt/tickvault/data/state/trading-safety.state.json`; check both `/opt/tickvault/data/trading-safety.state.json` and `/opt/tickvault/data/state/trading-safety.state.json` and copy whichever exists (plus any unarchived local SEBI audit tables) to S3 before touching EC2:
   ```bash
   STAMP=$(date -u +%Y-%m-%dT%H%M%SZ)
   for p in /opt/tickvault/data/trading-safety.state.json /opt/tickvault/data/state/trading-safety.state.json; do
     [ -f "$p" ] && aws s3 cp "$p" "s3://tv-prod-cold/pre-recreate-backup/${STAMP}/$(basename "$(dirname "$p")")-$(basename "$p")" --region ap-south-1
   done
   ```
   If any SEBI audit table rows on local QuestDB have not yet been exported to `s3://tv-prod-cold` under a verified `DONE` marker, export/preserve them to `s3://tv-prod-cold/pre-recreate-backup/${STAMP}/` first.

---

## Step 1 (Trap A — Disable Termination Protection)

`deploy/aws/terraform/main.tf:484` locks `disable_api_termination = true` on `aws_instance.tv_app`. Turn it off on `<OLD_ID>` first so Terraform is permitted to replace the instance:

```bash
aws ec2 modify-instance-attribute \
  --region ap-south-1 \
  --instance-id "$OLD_ID" \
  --no-disable-api-termination
```

The new replacement instance will automatically launch with `disable_api_termination = true` restored from `main.tf:484`.

---

## Step 2 — Terraform Clean Replace (`t4g.large`, `40 GB gp3`, No EIP)

`deploy/aws/terraform/variables.tf` already defaults to Quote 73's locked settings:

- `instance_type = "t4g.large"`
- `ebs_gp3_size_gb = 40` (`ebs_gp3_iops = 3000`, `ebs_gp3_throughput = 125`)
- `enable_eip = false`
- `attach_eip = false`

Because `aws_instance.tv_app` lists `root_block_device[0].volume_size` in `lifecycle.ignore_changes` (`deploy/aws/terraform/main.tf:542-551`), a normal `terraform apply` leaves the old 150 GB volume untouched. Run an explicit replace from `deploy/aws/terraform/`:

```bash
terraform init
terraform plan -replace=aws_instance.tv_app
```

Review the plan carefully:
- `aws_instance.tv_app` must be the **only** replaced compute resource (`1 to add, 1 to destroy` for the instance, with `volume_size = 40`, `instance_type = "t4g.large"`).
- All **14** Terraform files with live HCL references to `aws_instance.tv_app` (`alarms.tf`, `app-alarms.tf`, `budget-guards.tf`, `budget-killswitch-lambda.tf`, `budget.tf`, `deploy-watchdog-lambda.tf`, `main.tf`, `market-hours-liveness-alarm.tf`, `market-open-readiness-lambda.tf`, `oidc.tf`, `operator-control-lambda.tf`, `outputs.tf`, `questdb-console.tf`, `start-watchdog-lambda.tf`) automatically rewire `aws_instance.tv_app.id` and `aws_instance.tv_app.private_ip` in the same apply.

Apply once the plan matches:

```bash
terraform apply -replace=aws_instance.tv_app
NEW_ID=$(terraform output -raw instance_id)
echo "NEW_ID=$NEW_ID"
```

Wait until SSM Agent registers `Online` and cloud-init `user-data` completes on `$NEW_ID` (typically 2–4 minutes):

```bash
aws ssm describe-instance-information --region ap-south-1 \
  --filters Key=InstanceIds,Values="$NEW_ID" \
  --query 'InstanceInformationList[0].[InstanceId,PingStatus,LastPingDateTime]' --output table
```

---

## Step 3 (Trap C — Immediate `deploy-aws.yml` Dispatch)

**Expected first-boot behavior (honest note):** `deploy/aws/terraform/user-data.sh.tftpl:245` runs:

```bash
sudo -u ec2-user docker compose up -d || echo "user-data: WARNING compose up deferred (tickvault-host ensure-questdb will retry)"
```

On a brand-new instance, this first-boot `docker compose up -d` is **expected to skip or fail cleanly** (`|| echo`) because:
1. SSM QuestDB PG credentials are provisioned during deploy, and
2. `/opt/tickvault/bin/tickvault-host` (which derives and writes `TV_QDB_CPUSET=0-1` and `QDB_MEM_LIMIT=3g` for the 2-vCPU / 8 GiB `t4g.large` host into `/opt/tickvault/repo/deploy/docker/.env`) is installed by `deploy-aws.yml`, not by `user-data`.

Immediately dispatch `deploy-aws.yml` (`deploy-aws.yml` discovers `$NEW_ID` automatically via the `Name=tv-prod-app` tag):

```bash
gh workflow run deploy-aws.yml --ref main -f automatic_retry=false
```

Watch the workflow run to completion and verify **all four** live health markers in the run log:

1. `tv-smoke-test PASSED`
2. `QUESTDB-UP` (QuestDB answering `:9000` with `TV_QDB_CPUSET=0-1` and `QDB_MEM_LIMIT=3g`)
3. 60-second readiness check with `NRestarts=0`
4. `LOG-INGESTION-SMOKE OK` (fresh app log lines reaching CloudWatch `/tickvault/prod/app`)

Also confirm on `$NEW_ID` (via SSM):
- `df -h /` reports the new `40 GB` root volume.
- Restore `trading-safety.state.json` from the Pre-Flight S3 backup to its exact original path (`/opt/tickvault/data/state/trading-safety.state.json` and/or `/opt/tickvault/data/trading-safety.state.json`) if safety-state continuity is needed, then restart `tickvault` if restored while running.

---

## Step 4 (Trap B — Clean Up Orphaned 150 GB Volume + Rollback Snapshot)

**Do NOT run this step until Step 3 is 100% verified healthy on `$NEW_ID`.**

`deploy/aws/terraform/main.tf:499` sets `delete_on_termination = false` on `root_block_device`, so terminating `$OLD_ID` leaves the old **150 GB gp3** volume in state `available` billing **`~$13.68/mo`** (`150 GB × $0.0912/GB`, before GST) until explicitly deleted.

1. Confirm `$OLD_VOL_ID` is `available` (unattached) and delete it:
   ```bash
   aws ec2 describe-volumes --region ap-south-1 \
     --filters Name=status,Values=available Name=tag:Name,Values=tv-prod-root \
     --query 'Volumes[*].[VolumeId,Size,State,CreateTime]' --output table

   aws ec2 delete-volume --region ap-south-1 --volume-id "$OLD_VOL_ID"
   ```
2. Delete the temporary 150 GB `downsize-instance.yml` rollback snapshot (tagged `Name=tv-prod-pre-downsize-rollback`, `tv-delete-after=<YYYY-MM-DD>` = creation date + 7 days, billing **`~$7.50/mo`** until deleted):
   ```bash
   aws ec2 describe-snapshots --region ap-south-1 --owner-ids self \
     --filters Name=tag:Name,Values=tv-prod-pre-downsize-rollback \
     --query 'Snapshots[*].[SnapshotId,VolumeSize,StartTime,Tags]' --output table

   aws ec2 delete-snapshot --region ap-south-1 --snapshot-id <SNAP_ID>
   ```

---

## Step 5 — Rotate `EC2_INSTANCE_ID` GitHub Actions Secret

Update the repository secret `EC2_INSTANCE_ID` to `$NEW_ID` to clear stale-secret drift warnings across `deploy-aws.yml`, `downsize-instance.yml`, and `aws-control.yml`:

```bash
gh secret set EC2_INSTANCE_ID --body "$NEW_ID"
```

---

## Step 6 — Jan 1, 2027 UTC Follow-Up Reminder

On or after **`2027-01-01 00:00 UTC`**, flip the single line in `deploy/aws/terraform/budget.tf:279`:

```hcl
limit_amount = "27" # was "80" for December 2026
```

Then run `terraform apply` (outside `08:40–15:52 IST`). All Rust budget Lambdas and lockstep guards already auto-switch to the `$27` ceiling at `2027-01-01 00:00 UTC`; `budget.tf:279` is the sole manual Terraform flip required.

---

## Rollback & Honest Limits

- **Before Step 4 deletes `$OLD_VOL_ID` / `<SNAP_ID>`:** The entire pre-recreate 150 GB root disk remains intact in AWS (`available` volume and/or rollback snapshot) and can be re-attached or restored to a replacement instance outside market hours.
- **After Step 4 deletes `$OLD_VOL_ID` / `<SNAP_ID>`:** Historical QuestDB partitions and raw WAL archives remain durable in `s3://tv-prod-cold`, and backed-up state files live under `s3://tv-prod-cold/pre-recreate-backup/`. Any unarchived local files not backed up in Pre-Flight (Trap D) cannot be recovered.
- **Honest non-claims:** All INR/USD savings (`~$10/mo` / `~₹920/mo` incl. GST, `~$13.68/mo` orphaned volume, `~$7.50/mo` rollback snapshot, sub-`₹2,500/mo` stack target) are estimates based on `ap-south-1` `gp3` list pricing and Quote 73's weekday runtime profile, not a hard AWS billing guarantee. This runbook is executed manually by the operator out-of-band; Terraform and CI never recreate `aws_instance.tv_app` automatically.
