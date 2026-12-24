//! Morning check of the server's public address (owner Quote 68, step 3,
//! 2026-12-24). Mode `address_check` of the start-watchdog Lambda, every
//! 5 minutes on weekdays, and again after each `muhurat_check`.
//!
//! **Why.** Once the kept fixed address (Elastic IP) is detached, every start
//! gets a new random address, and Dhan has refused fresh AWS addresses before
//! (three of them, HTTP 429, on 1 June 2026). This check puts the kept address
//! back by itself before 09:00 IST when Dhan does not take the random one.
//!
//! **What it reads.** The instance (state, launch time, public address), the
//! kept address, and the app's own proof in SSM
//! (`/tickvault/<env>/feed-address-status`, written by the app's
//! `feed_address_proof`).
//!
//! **What it decides** ([`decide`], first match wins):
//!
//! | | Condition | Result |
//! |---|---|---|
//! | a | the kept address is already on the server, or (after b) the server is not running | nothing |
//! | b | the kept address is on something else, server running or not | error, never taken over |
//! | c | up over 3 minutes with no public address | attach |
//! | d | `refused` written after this launch | attach |
//! | e | trading day, 08:44–08:57 IST, launched 8+ minutes ago, no `ok` written after this launch | attach |
//! | f | anything else | nothing |
//!
//! After 08:57 IST a missing proof never attaches: swapping the address under
//! working sockets would lose ticks. The window ends there because the swap is
//! silent for sockets that are up: the app's idle watchdog needs 27 s to
//! notice, then it redials, and the pre-open ticks start at 09:00. A read that
//! failed counts as a missing proof only inside that window.
//!
//! Just before an attach the proof is read and judged once more. If the app
//! took its `refused` back in between (a socket connected), nothing happens.
//!
//! **What it can do.** Attach the one kept address to the one server
//! (`AllowReassociation = false`). It never detaches, releases, buys, starts
//! or stops anything, never logs in to Dhan, and sends no message of its own.
//! Once an hour the same call runs with `DryRun`, so a lost permission is
//! found on a quiet day and not on the morning it is needed.
//!
//! **What it reports.** A needed attach that failed returns an error at any
//! hour, so the existing `start-watchdog-errors` alarm pages. The address held
//! by something else, or a permission AWS refuses, returns an error only in
//! the day's first run (08:31 IST, [`is_first_run_of_day`]) and is logged with
//! its code in every other: an error every few minutes would hold that alarm
//! red all day, and a server that failed to start at 08:45 could not page.
//!
//! **Honest limits.**
//! - `ok` proves one main-feed socket. The four contract sockets dial at about
//!   09:09 IST; if Dhan refuses those, the app stores `refused_partial` and
//!   this check does NOTHING but log it, because attaching would cut the
//!   socket that works, in session. That needs a fresh owner decision (scope
//!   lock, 2026-12-24 second section). Until then a person watches 09:09 to
//!   09:15 on the first detached morning (`docs/runbooks/eip-release.md`).
//! - If Dhan refuses the account rather than the address (what the 1 June note
//!   concluded), the kept address does not help.
//! - A weekend Muhurat session has rules c and d only, once every 15 minutes.
//!   Its first run of the day is the 08:30 IST `muhurat_check`.

use chrono::{DateTime, Duration, FixedOffset, Offset, Timelike, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use crate::start_watchdog::{Ec2Api, InstanceDesc, SsmApi};

/// Env var: the kept address's allocation id; empty when none is kept.
pub const KEPT_EIP_ALLOCATION_ID_ENV: &str = "KEPT_EIP_ALLOCATION_ID";
/// Env var: the SSM parameter the app writes its proof to.
pub const FEED_ADDRESS_PARAM_ENV: &str = "FEED_ADDRESS_PARAM";
/// The parameter when the env var is absent.
pub const DEFAULT_FEED_ADDRESS_PARAM: &str = "/tickvault/prod/feed-address-status";

/// Rule c: a random address can take a moment to show after a start.
pub const NO_ADDRESS_GRACE_MINUTES: i64 = 3;
/// Rule e: the app needs this long after a launch to connect and prove it.
pub const PROOF_GRACE_MINUTES: i64 = 8;
/// Rule e's window in IST minutes of day, both ends included. An attach in its
/// last second is healed by about 08:59 (27 s until the app notices, then the
/// redial), before the first pre-open tick at 09:00.
pub const PROOF_WINDOW_OPEN_IST_MINUTES: u32 = 8 * 60 + 44;
/// See [`PROOF_WINDOW_OPEN_IST_MINUTES`].
pub const PROOF_WINDOW_CLOSE_IST_MINUTES: u32 = 8 * 60 + 57;
/// The permission test runs in the first run of each UTC clock hour (half past
/// in IST): runs are 5 minutes apart, so exactly one falls in these minutes.
pub const PERMISSION_TEST_MINUTES: u32 = 5;
/// The day's first run is the 08:31 IST one, with its delay and its automatic
/// retries (on a Muhurat date also the 08:30 `muhurat_check`, inside the same
/// 5-minute alarm period), and it is always a permission-test run.
pub const FIRST_RUN_OPEN_IST_MINUTES: u32 = 8 * 60 + 30;

/// The format version of the app's value this reader knows.
const STATUS_VERSION: u32 = 1;

/// Settings of one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressEnv {
    pub instance_id: String,
    /// Empty = no address is kept: the check does nothing.
    pub allocation_id: String,
    pub status_param: String,
}

impl AddressEnv {
    /// Reads the settings through `get`.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let read = |key: &str| get(key).map(|v| v.trim().to_string()).unwrap_or_default();
        let status_param = read(FEED_ADDRESS_PARAM_ENV);
        Self {
            instance_id: read("EC2_INSTANCE_ID"),
            allocation_id: read(KEPT_EIP_ALLOCATION_ID_ENV),
            status_param: if status_param.is_empty() {
                DEFAULT_FEED_ADDRESS_PARAM.to_string()
            } else {
                status_param
            },
        }
    }
}

/// The kept address as AWS describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeptAddress {
    pub association_id: Option<String>,
    pub instance_id: Option<String>,
    pub network_interface_id: Option<String>,
}

impl KeptAddress {
    fn is_on(&self, instance_id: &str) -> bool {
        self.instance_id.as_deref() == Some(instance_id)
    }

    fn is_free(&self) -> bool {
        self.association_id.is_none()
            && self.instance_id.is_none()
            && self.network_interface_id.is_none()
    }
}

/// What the hourly permission test showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionTest {
    /// AWS answered `DryRunOperation`: the real call would be allowed.
    Permitted,
    /// AWS answered `UnauthorizedOperation`.
    Refused(String),
    /// Any other answer (throttle, timeout): nothing learned this hour.
    Unproven(String),
}

/// The two address calls.
#[allow(async_fn_in_trait)] // APPROVED: handler is generic over the trait (no dyn); futures awaited inline.
pub trait AddressApi {
    /// `Ok(None)` = AWS knows no such address.
    async fn describe_kept(&self, allocation_id: &str) -> Result<Option<KeptAddress>, String>;
    /// Attach the address, never taking it from something else.
    async fn associate(&self, allocation_id: &str, instance_id: &str) -> Result<(), String>;
    /// The same call with `DryRun`: changes nothing.
    async fn test_permission(&self, allocation_id: &str, instance_id: &str) -> PermissionTest;
}

/// The app's verdict on the current address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedState {
    /// One main-feed socket held.
    Ok,
    /// No main-feed socket gets in.
    Refused,
    /// One is in, two or more others are refused. Reported, never acted on.
    RefusedPartial,
    /// No proof either way; takes back an earlier `refused`.
    Trying,
}

/// The app's stored proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct FeedStatus {
    v: u32,
    pub state: FeedState,
    pub written_unix: i64,
}

impl FeedStatus {
    /// A proof written before this launch is about an earlier address.
    fn is_after(self, launch: DateTime<Utc>) -> bool {
        self.written_unix >= launch.timestamp()
    }
}

/// Parses the app's value. Anything unknown is no proof.
#[must_use]
pub fn parse_status(raw: &str) -> Option<FeedStatus> {
    serde_json::from_str::<FeedStatus>(raw)
        .ok()
        .filter(|status| status.v == STATUS_VERSION)
}

/// What to do about the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Nothing(&'static str),
    HeldElsewhere,
    Attach(&'static str),
}

fn ist_minutes(now: DateTime<Utc>) -> u32 {
    let ist = FixedOffset::east_opt(crate::time::IST_OFFSET_SECS).unwrap_or_else(|| Utc.fix());
    let local = now.with_timezone(&ist);
    local.hour() * 60 + local.minute()
}

/// `true` in rule e's window on an NSE trading day.
#[must_use]
pub fn in_proof_window(now: DateTime<Utc>) -> bool {
    crate::nse_calendar::is_nse_trading_day_at(now)
        && (PROOF_WINDOW_OPEN_IST_MINUTES..=PROOF_WINDOW_CLOSE_IST_MINUTES)
            .contains(&ist_minutes(now))
}

/// `true` in the day's first run: the only one whose standing problems (the
/// address held elsewhere, a permission refused) return an error.
#[must_use]
pub fn is_first_run_of_day(now: DateTime<Utc>) -> bool {
    (FIRST_RUN_OPEN_IST_MINUTES..FIRST_RUN_OPEN_IST_MINUTES + PERMISSION_TEST_MINUTES)
        .contains(&ist_minutes(now))
}

/// The whole decision, first match wins (the table in the module header).
/// Pure.
#[must_use]
pub fn decide(
    now: DateTime<Utc>,
    instance_id: &str,
    server: &InstanceDesc,
    kept: &KeptAddress,
    status: Option<FeedStatus>,
) -> Decision {
    if kept.is_on(instance_id) {
        return Decision::Nothing("already_attached");
    }
    // Before the server's state: only the 08:31 run reports this, and the
    // server may still be starting then.
    if !kept.is_free() {
        return Decision::HeldElsewhere;
    }
    if server.state != "running" {
        return Decision::Nothing("server_not_running");
    }
    // AWS always gives a running server a launch time; without one no proof
    // can be placed before or after it.
    let Some(launch) = server.launch_time else {
        return Decision::Nothing("no_launch_time");
    };
    let up_for = now - launch;
    if server.public_ip.is_none() && up_for >= Duration::minutes(NO_ADDRESS_GRACE_MINUTES) {
        return Decision::Attach("no_public_address");
    }
    // `trying` is the app saying it has no proof.
    let current = status
        .filter(|s| s.is_after(launch))
        .map(|s| s.state)
        .filter(|state| *state != FeedState::Trying);
    if current == Some(FeedState::Refused) {
        return Decision::Attach("dhan_refused");
    }
    if current.is_none() && in_proof_window(now) && up_for >= Duration::minutes(PROOF_GRACE_MINUTES)
    {
        return Decision::Attach("no_proof_before_open");
    }
    Decision::Nothing(match current {
        // Never attaches: it would cut the socket that works.
        Some(FeedState::RefusedPartial) => "some_sockets_refused",
        Some(_) => "address_accepted",
        None => "waiting_for_proof",
    })
}

/// A failed read is an error only while it decides the morning; at any other
/// time the next run, 5 minutes later, reads again.
fn read_failed(what: &str, reason: &str, now: DateTime<Utc>) -> Result<Value, String> {
    let matters = in_proof_window(now);
    error!(
        code = "LAMBDA-AWS-01",
        call = what,
        error = reason,
        matters,
        "address_check — a read failed; nothing changed"
    );
    if matters {
        return Err(format!("address_check: {what} failed: {reason}"));
    }
    Ok(json!({"mode": "address_check", "decision": "read_failed", "attached": false}))
}

/// Attaches the kept address and reads it back. A lost reply counts as done
/// when the read-back shows the address on this server.
async fn attach<A: AddressApi>(
    env: &AddressEnv,
    addresses: &A,
    reason: &'static str,
) -> Result<Value, String> {
    let sent = addresses
        .associate(&env.allocation_id, &env.instance_id)
        .await;
    let on_server = addresses
        .describe_kept(&env.allocation_id)
        .await
        .map(|kept| kept.is_some_and(|k| k.is_on(&env.instance_id)));
    // An accepted call whose read-back failed is taken at AWS's word.
    let done = match &on_server {
        Ok(on) => *on,
        Err(_) => sent.is_ok(),
    };
    if done {
        warn!(
            reason,
            "address_check — the kept fixed address is attached to the server again; it stays \
             until it is detached on purpose"
        );
        return Ok(json!({"mode": "address_check", "decision": reason, "attached": true}));
    }
    let why = match sent {
        Err(exc) => exc,
        Ok(()) => "accepted, but the address is not on the server".to_string(),
    };
    error!(
        code = "LAMBDA-AWS-02",
        reason,
        error = %why,
        "address_check — the kept fixed address could NOT be attached; the live feed may stay \
         down on the current address. Attach it by hand: EC2 console, Elastic IPs"
    );
    Err(format!("address_check: attach ({reason}) failed: {why}"))
}

async fn read_status<S: SsmApi>(env: &AddressEnv, ssm: &S) -> Option<FeedStatus> {
    match ssm.get_parameter(&env.status_param).await {
        Ok(raw) => parse_status(&raw),
        Err(exc) => {
            info!(error = %exc, "address_check — no app proof could be read");
            None
        }
    }
}

/// A standing problem: an error in the day's first run, a quiet result in the
/// others (each is logged with its code by the caller).
fn standing_problem(
    decision: &'static str,
    why: String,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    if is_first_run_of_day(now) {
        return Err(why);
    }
    Ok(json!({"mode": "address_check", "decision": decision, "attached": false}))
}

/// One check of the address, without the permission test.
async fn check<E: Ec2Api, S: SsmApi, A: AddressApi>(
    env: &AddressEnv,
    ec2: &E,
    ssm: &S,
    addresses: &A,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    let server = match ec2.describe(&env.instance_id).await {
        Ok(Some(server)) => server,
        Ok(None) => return read_failed("DescribeInstances", "no such instance", now),
        Err(exc) => return read_failed("DescribeInstances", &exc, now),
    };
    let kept = match addresses.describe_kept(&env.allocation_id).await {
        Ok(Some(kept)) => kept,
        Ok(None) => return read_failed("DescribeAddresses", "no such address", now),
        Err(exc) => return read_failed("DescribeAddresses", &exc, now),
    };
    let status = read_status(env, ssm).await;
    let decision = decide(now, &env.instance_id, &server, &kept, status);
    info!(
        ?decision,
        ?status,
        state = %server.state,
        has_public_address = server.public_ip.is_some(),
        "address_check — decided"
    );
    match decision {
        Decision::Nothing(why) => {
            if why == "some_sockets_refused" {
                warn!(
                    "address_check — Dhan accepted a main-feed socket on the current address \
                     but refuses others; nothing is changed by itself. See step A2.5 of \
                     docs/runbooks/eip-release.md"
                );
            }
            Ok(json!({"mode": "address_check", "decision": why, "attached": false}))
        }
        Decision::HeldElsewhere => {
            error!(
                code = "LAMBDA-AWS-02",
                "address_check — the kept fixed address is attached to something else; it is \
                 not taken away, so there is no fallback until it is freed"
            );
            standing_problem(
                "held_elsewhere",
                "address_check: the kept address is attached to something else".to_string(),
                now,
            )
        }
        Decision::Attach(_) => {
            // A socket may have connected since the first read, and the swap
            // would cut it: judge the newest proof just before the call.
            let newest = read_status(env, ssm).await;
            match decide(now, &env.instance_id, &server, &kept, newest) {
                Decision::Attach(reason) => attach(env, addresses, reason).await,
                changed => {
                    info!(
                        ?changed,
                        ?newest,
                        "address_check — the app's proof changed before the attach; nothing done"
                    );
                    Ok(json!({
                        "mode": "address_check", "decision": "proof_changed", "attached": false
                    }))
                }
            }
        }
    }
}

/// The hourly permission test. `Err` only when AWS refused the permission, in
/// the day's first run.
async fn permission_test<A: AddressApi>(
    env: &AddressEnv,
    addresses: &A,
    now: DateTime<Utc>,
) -> Result<(), String> {
    match addresses
        .test_permission(&env.allocation_id, &env.instance_id)
        .await
    {
        PermissionTest::Permitted => {
            info!("address_check — fixed-address fallback ready");
            Ok(())
        }
        PermissionTest::Unproven(why) => {
            warn!(error = %why, "address_check — the permission test gave no answer this hour");
            Ok(())
        }
        PermissionTest::Refused(why) => {
            error!(
                code = "LAMBDA-AWS-02",
                error = %why,
                "address_check — AWS does not allow this Lambda to attach the kept fixed \
                 address, so the morning fallback cannot work"
            );
            standing_problem(
                "attach_not_permitted",
                format!("address_check: attach not permitted: {why}"),
                now,
            )
            .map(|_| ())
        }
    }
}

/// One full run: the check first, then the hourly permission test. The
/// check's error wins when both fail.
pub async fn run_address_check<E: Ec2Api, S: SsmApi, A: AddressApi>(
    env: &AddressEnv,
    ec2: &E,
    ssm: &S,
    addresses: &A,
    now: DateTime<Utc>,
) -> Result<Value, String> {
    if env.allocation_id.is_empty() || env.instance_id.is_empty() {
        info!("address_check — no fixed address is kept; nothing to do");
        return Ok(
            json!({"mode": "address_check", "decision": "no_kept_address", "attached": false}),
        );
    }
    let checked = check(env, ec2, ssm, addresses, now).await;
    if now.minute() < PERMISSION_TEST_MINUTES {
        let tested = permission_test(env, addresses, now).await;
        let out = checked?;
        tested?;
        return Ok(out);
    }
    checked
}

/// The live EC2 client.
pub struct SdkAddresses {
    client: aws_sdk_ec2::Client,
}

impl SdkAddresses {
    #[must_use]
    pub fn new(client: aws_sdk_ec2::Client) -> Self {
        Self { client }
    }

    fn associate_request(
        &self,
        allocation_id: &str,
        instance_id: &str,
    ) -> aws_sdk_ec2::operation::associate_address::builders::AssociateAddressFluentBuilder {
        self.client
            .associate_address()
            .allocation_id(allocation_id)
            .instance_id(instance_id)
            .allow_reassociation(false)
    }
}

/// Reads a `DryRun` reply: EC2 always answers one with an error, and the
/// error code says whether the real call would have been allowed. Any other
/// code leads the text, because the runbook tells the reader to look it up.
#[must_use]
pub fn classify_permission_test(code: Option<&str>, text: String) -> PermissionTest {
    match code {
        Some("DryRunOperation") => PermissionTest::Permitted,
        Some("UnauthorizedOperation") => PermissionTest::Refused(text),
        other => PermissionTest::Unproven(format!("{}: {text}", other.unwrap_or("no code"))),
    }
}

impl AddressApi for SdkAddresses {
    async fn describe_kept(&self, allocation_id: &str) -> Result<Option<KeptAddress>, String> {
        let resp = self
            .client
            .describe_addresses()
            .allocation_ids(allocation_id)
            .send()
            .await
            .map_err(|e| aws_sdk_ec2::error::DisplayErrorContext(&e).to_string())?;
        let some = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
        Ok(resp.addresses().first().map(|a| KeptAddress {
            association_id: some(a.association_id()),
            instance_id: some(a.instance_id()),
            network_interface_id: some(a.network_interface_id()),
        }))
    }

    async fn associate(&self, allocation_id: &str, instance_id: &str) -> Result<(), String> {
        self.associate_request(allocation_id, instance_id)
            .send()
            .await
            .map(|_| ())
            .map_err(|e| aws_sdk_ec2::error::DisplayErrorContext(&e).to_string())
    }

    async fn test_permission(&self, allocation_id: &str, instance_id: &str) -> PermissionTest {
        use aws_sdk_ec2::error::ProvideErrorMetadata;
        match self
            .associate_request(allocation_id, instance_id)
            .dry_run(true)
            .send()
            .await
        {
            // EC2 never answers a dry run with success.
            Ok(_) => PermissionTest::Unproven("unexpected success reply".to_string()),
            Err(e) => classify_permission_test(
                e.code(),
                aws_sdk_ec2::error::DisplayErrorContext(&e).to_string(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::cell::{Cell, RefCell};

    const SERVER: &str = "i-0server";
    const KEPT: &str = "eipalloc-0kept";

    /// Monday 28 December 2026, IST.
    fn ist(h: u32, m: u32) -> DateTime<Utc> {
        ist_on(28, h, m)
    }

    fn ist_on(day: u32, h: u32, m: u32) -> DateTime<Utc> {
        FixedOffset::east_opt(crate::time::IST_OFFSET_SECS)
            .expect("offset")
            .with_ymd_and_hms(2026, 12, day, h, m, 0)
            .single()
            .expect("valid time")
            .with_timezone(&Utc)
    }

    fn up(launch: DateTime<Utc>) -> InstanceDesc {
        InstanceDesc {
            state: "running".to_string(),
            launch_time: Some(launch),
            public_ip: Some("203.0.113.7".to_string()),
        }
    }

    fn on(instance: &str) -> KeptAddress {
        KeptAddress {
            association_id: Some("eipassoc-1".to_string()),
            instance_id: Some(instance.to_string()),
            network_interface_id: Some("eni-1".to_string()),
        }
    }

    fn status(state: FeedState, written: DateTime<Utc>) -> Option<FeedStatus> {
        Some(FeedStatus {
            v: 1,
            state,
            written_unix: written.timestamp(),
        })
    }

    /// The exact bytes the app writes
    /// (`feed_address_proof::tests::test_status_value_is_the_golden_wire_value`).
    #[test]
    fn test_parse_status_reads_what_the_app_writes() {
        let ok = parse_status(r#"{"v":1,"state":"ok","written_unix":1798104590}"#).expect("ok");
        assert_eq!(ok.state, FeedState::Ok);
        assert_eq!(ok.written_unix, 1_798_104_590);
        assert_eq!(
            parse_status(r#"{"v":1,"state":"refused","written_unix":1798104590}"#).map(|s| s.state),
            Some(FeedState::Refused)
        );
        for (word, state) in [
            ("refused_partial", FeedState::RefusedPartial),
            ("trying", FeedState::Trying),
        ] {
            let raw = format!(r#"{{"v":1,"state":"{word}","written_unix":1798104590}}"#);
            assert_eq!(parse_status(&raw).map(|s| s.state), Some(state));
        }
        for bad in [
            "",
            "ok",
            "{}",
            r#"{"v":2,"state":"ok","written_unix":1}"#,
            r#"{"v":1,"state":"fine","written_unix":1}"#,
            r#"{"v":1,"state":"ok"}"#,
        ] {
            assert_eq!(parse_status(bad), None, "{bad}");
        }
    }

    #[test]
    fn test_decide_row_a_nothing_when_stopped_or_already_attached() {
        let now = ist(8, 46);
        let mut stopped = up(ist(8, 30));
        stopped.state = "stopped".to_string();
        assert_eq!(
            decide(now, SERVER, &stopped, &KeptAddress::default(), None),
            Decision::Nothing("server_not_running")
        );
        // Even with a refusal: the fixed address is already in use.
        assert_eq!(
            decide(
                now,
                SERVER,
                &up(ist(8, 30)),
                &on(SERVER),
                status(FeedState::Refused, ist(8, 34))
            ),
            Decision::Nothing("already_attached")
        );
    }

    #[test]
    fn test_decide_row_b_never_takes_the_address_from_something_else() {
        let now = ist(8, 46);
        assert_eq!(
            decide(now, SERVER, &up(ist(8, 30)), &on("i-0other"), None),
            Decision::HeldElsewhere
        );
        // Still starting at 08:31, the only run that reports it.
        let mut starting = up(ist(8, 30));
        starting.state = "pending".to_string();
        assert_eq!(
            decide(ist(8, 31), SERVER, &starting, &on("i-0other"), None),
            Decision::HeldElsewhere
        );
        let on_a_bare_interface = KeptAddress {
            association_id: Some("eipassoc-2".to_string()),
            instance_id: None,
            network_interface_id: Some("eni-2".to_string()),
        };
        assert_eq!(
            decide(now, SERVER, &up(ist(8, 30)), &on_a_bare_interface, None),
            Decision::HeldElsewhere
        );
    }

    #[test]
    fn test_decide_row_c_attaches_after_three_minutes_without_an_address() {
        let mut server = up(ist(11, 0));
        server.public_ip = None;
        let free = KeptAddress::default();
        assert_eq!(
            decide(ist(11, 2), SERVER, &server, &free, None),
            Decision::Nothing("waiting_for_proof")
        );
        assert_eq!(
            decide(ist(11, 3), SERVER, &server, &free, None),
            Decision::Attach("no_public_address")
        );
    }

    #[test]
    fn test_decide_row_d_attaches_on_a_refusal_of_this_launch_only() {
        let free = KeptAddress::default();
        // Any hour, any day: no main-feed socket is up.
        for now in [ist(8, 36), ist(12, 1), ist_on(25, 10, 6)] {
            let launch = now - Duration::minutes(6);
            let server = up(launch);
            assert_eq!(
                decide(
                    now,
                    SERVER,
                    &server,
                    &free,
                    status(FeedState::Refused, launch + Duration::minutes(4))
                ),
                Decision::Attach("dhan_refused")
            );
            assert_eq!(
                decide(
                    now,
                    SERVER,
                    &server,
                    &free,
                    status(FeedState::Refused, launch - Duration::minutes(1))
                ),
                Decision::Nothing("waiting_for_proof"),
                "a refusal of an earlier address"
            );
        }
    }

    #[test]
    fn test_decide_row_e_attaches_without_proof_only_before_the_open() {
        let free = KeptAddress::default();
        let server = up(ist(8, 30));
        for (h, m, attach) in [
            (8, 41, false),
            (8, 43, false),
            (8, 44, true),
            (8, 46, true),
            (8, 51, true),
            (8, 56, true),
            (8, 57, true),
            (8, 58, false),
            (8, 59, false),
            (9, 1, false),
            (12, 0, false),
        ] {
            let want = if attach {
                Decision::Attach("no_proof_before_open")
            } else {
                Decision::Nothing("waiting_for_proof")
            };
            assert_eq!(
                decide(ist(h, m), SERVER, &server, &free, None),
                want,
                "{h}:{m}"
            );
            // Yesterday's proof is about yesterday's address.
            assert_eq!(
                decide(
                    ist(h, m),
                    SERVER,
                    &server,
                    &free,
                    status(FeedState::Ok, ist(8, 29))
                ),
                want,
                "{h}:{m} old proof"
            );
            assert_eq!(
                decide(
                    ist(h, m),
                    SERVER,
                    &server,
                    &free,
                    status(FeedState::Ok, ist(8, 32))
                ),
                Decision::Nothing("address_accepted"),
                "{h}:{m} proven"
            );
        }
        // A server started late gets its eight minutes first.
        let late = up(ist(8, 45));
        assert_eq!(
            decide(ist(8, 51), SERVER, &late, &free, None),
            Decision::Nothing("waiting_for_proof")
        );
        assert_eq!(
            decide(ist(8, 56), SERVER, &late, &free, None),
            Decision::Attach("no_proof_before_open")
        );
        // Christmas is an NSE holiday, the 26th a Saturday.
        for day in [25, 26] {
            assert_eq!(
                decide(
                    ist_on(day, 8, 46),
                    SERVER,
                    &up(ist_on(day, 8, 30)),
                    &free,
                    None
                ),
                Decision::Nothing("waiting_for_proof")
            );
        }
    }

    #[test]
    fn test_decide_without_a_launch_time_does_nothing() {
        let mut server = up(ist(8, 30));
        server.launch_time = None;
        server.public_ip = None;
        assert_eq!(
            decide(ist(8, 46), SERVER, &server, &KeptAddress::default(), None),
            Decision::Nothing("no_launch_time")
        );
    }

    /// Every minute of a trading day against launch, proof time and proof
    /// kind: a server that proved its address since launch is never touched
    /// (not even when some of its sockets are refused), and after 08:57 IST
    /// only a refusal or a missing address attaches. `trying` is no proof.
    #[test]
    fn test_decide_never_swaps_a_proven_or_unproven_address_in_session() {
        let free = KeptAddress::default();
        let midnight = ist(0, 0);
        for minute in 0..(24 * 60) {
            let now = midnight + Duration::minutes(minute);
            for up_minutes in [0, 2, 3, 7, 8, 9, 30, 200, 2_000] {
                let launch = now - Duration::minutes(up_minutes);
                for proof_offset in [-300, -1, 0, 1, 5, 100] {
                    let written = launch + Duration::minutes(proof_offset);
                    for proof in [
                        None,
                        status(FeedState::Ok, written),
                        status(FeedState::Refused, written),
                        status(FeedState::RefusedPartial, written),
                        status(FeedState::Trying, written),
                    ] {
                        let got = decide(now, SERVER, &up(launch), &free, proof);
                        let current = proof.filter(|_| proof_offset >= 0).map(|p| p.state);
                        match current {
                            Some(FeedState::Ok) => {
                                assert_eq!(got, Decision::Nothing("address_accepted"));
                            }
                            Some(FeedState::Refused) => {
                                assert_eq!(got, Decision::Attach("dhan_refused"));
                            }
                            Some(FeedState::RefusedPartial) => {
                                assert_eq!(got, Decision::Nothing("some_sockets_refused"));
                            }
                            Some(FeedState::Trying) | None => {
                                let may = (8 * 60 + 44..=8 * 60 + 57).contains(&minute)
                                    && up_minutes >= 8;
                                assert_eq!(
                                    got == Decision::Attach("no_proof_before_open"),
                                    may,
                                    "minute {minute} up {up_minutes}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // ---- the run, against fakes ------------------------------------------

    struct FakeEc2(Result<Option<InstanceDesc>, String>);
    impl Ec2Api for FakeEc2 {
        async fn describe(&self, _id: &str) -> Result<Option<InstanceDesc>, String> {
            self.0.clone()
        }
        async fn start_instances(&self, _id: &str) -> Result<(), String> {
            panic!("address_check must never start the server");
        }
        async fn stop_instances(&self, _id: &str) -> Result<(), String> {
            panic!("address_check must never stop the server");
        }
    }

    struct FakeSsm(Result<String, String>);
    impl SsmApi for FakeSsm {
        async fn get_parameter(&self, _name: &str) -> Result<String, String> {
            self.0.clone()
        }
    }

    /// One reply per read, in order.
    struct ChangingSsm(RefCell<std::collections::VecDeque<Result<String, String>>>);
    impl ChangingSsm {
        fn new(replies: impl IntoIterator<Item = Result<String, String>>) -> Self {
            Self(RefCell::new(replies.into_iter().collect()))
        }
    }
    impl SsmApi for ChangingSsm {
        async fn get_parameter(&self, _name: &str) -> Result<String, String> {
            self.0.borrow_mut().pop_front().expect("one read too many")
        }
    }

    fn stored(state: &str, written: DateTime<Utc>) -> Result<String, String> {
        let written = written.timestamp();
        Ok(format!(
            r#"{{"v":1,"state":"{state}","written_unix":{written}}}"#
        ))
    }

    struct FakeAddresses {
        kept: RefCell<Result<Option<KeptAddress>, String>>,
        /// The associate reply, and whether AWS really attached it.
        reply: Result<(), String>,
        lands: bool,
        permission: PermissionTest,
        attaches: Cell<u32>,
        tests: Cell<u32>,
    }

    impl FakeAddresses {
        fn free() -> Self {
            Self {
                kept: RefCell::new(Ok(Some(KeptAddress::default()))),
                reply: Ok(()),
                lands: true,
                permission: PermissionTest::Permitted,
                attaches: Cell::new(0),
                tests: Cell::new(0),
            }
        }
    }

    impl AddressApi for FakeAddresses {
        async fn describe_kept(&self, id: &str) -> Result<Option<KeptAddress>, String> {
            assert_eq!(id, KEPT);
            self.kept.borrow().clone()
        }
        async fn associate(&self, id: &str, instance: &str) -> Result<(), String> {
            assert_eq!((id, instance), (KEPT, SERVER));
            self.attaches.set(self.attaches.get() + 1);
            if self.lands {
                *self.kept.borrow_mut() = Ok(Some(on(instance)));
            }
            self.reply.clone()
        }
        async fn test_permission(&self, _id: &str, _instance: &str) -> PermissionTest {
            self.tests.set(self.tests.get() + 1);
            self.permission.clone()
        }
    }

    fn env() -> AddressEnv {
        AddressEnv {
            instance_id: SERVER.to_string(),
            allocation_id: KEPT.to_string(),
            status_param: DEFAULT_FEED_ADDRESS_PARAM.to_string(),
        }
    }

    fn no_param() -> FakeSsm {
        FakeSsm(Err("ParameterNotFound".to_string()))
    }

    #[tokio::test]
    async fn test_run_address_check_attaches_once_and_then_leaves_it() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        let addresses = FakeAddresses::free();
        let out = run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 46))
            .await
            .expect("attached");
        assert_eq!(out["attached"], json!(true));
        assert_eq!(out["decision"], json!("no_proof_before_open"));
        let again = run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 51))
            .await
            .expect("quiet");
        assert_eq!(again["decision"], json!("already_attached"));
        assert_eq!(addresses.attaches.get(), 1);
    }

    #[tokio::test]
    async fn test_run_address_check_leaves_a_proven_address_alone() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        let written = ist(8, 32).timestamp();
        let ssm = FakeSsm(Ok(format!(
            r#"{{"v":1,"state":"ok","written_unix":{written}}}"#
        )));
        let addresses = FakeAddresses::free();
        let out = run_address_check(&env(), &ec2, &ssm, &addresses, ist(8, 46))
            .await
            .expect("quiet");
        assert_eq!(out["decision"], json!("address_accepted"));
        assert_eq!(addresses.attaches.get(), 0);
    }

    /// 2026-12-24: a server restarted at 11:00 during a Dhan outage stores
    /// `refused`, then its sockets come back while the 11:06 run is deciding.
    #[tokio::test]
    async fn test_a_proof_that_changes_before_the_attach_stops_it() {
        let ec2 = FakeEc2(Ok(Some(up(ist(11, 0)))));
        let refused = || stored("refused", ist(11, 3));
        for newest in [
            stored("trying", ist(11, 5)),
            stored("ok", ist(11, 5)),
            stored("refused", ist(10, 0)),
            Err("throttled".to_string()),
        ] {
            let addresses = FakeAddresses::free();
            let ssm = ChangingSsm::new([refused(), newest]);
            let out = run_address_check(&env(), &ec2, &ssm, &addresses, ist(11, 6))
                .await
                .expect("quiet");
            assert_eq!(out["decision"], json!("proof_changed"));
            assert_eq!(addresses.attaches.get(), 0);
        }
        // Still refused at the second read: attached.
        let addresses = FakeAddresses::free();
        let ssm = ChangingSsm::new([refused(), refused()]);
        let out = run_address_check(&env(), &ec2, &ssm, &addresses, ist(11, 6))
            .await
            .expect("attached");
        assert_eq!(out["decision"], json!("dhan_refused"));
        assert_eq!(addresses.attaches.get(), 1);
        // The same for a missing proof that arrives late in the morning.
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        let addresses = FakeAddresses::free();
        let ssm = ChangingSsm::new([no_param().0, stored("ok", ist(8, 45))]);
        run_address_check(&env(), &ec2, &ssm, &addresses, ist(8, 46))
            .await
            .expect("quiet");
        assert_eq!(addresses.attaches.get(), 0);
    }

    /// The known gap: contract sockets refused at 09:09 change nothing.
    #[tokio::test]
    async fn test_a_partial_refusal_is_reported_and_never_acted_on() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        let ssm = FakeSsm(stored("refused_partial", ist(8, 45)));
        for now in [ist(8, 46), ist(9, 11), ist(9, 16), ist(12, 6)] {
            let addresses = FakeAddresses::free();
            let out = run_address_check(&env(), &ec2, &ssm, &addresses, now)
                .await
                .expect("quiet");
            assert_eq!(out["decision"], json!("some_sockets_refused"));
            assert_eq!(addresses.attaches.get(), 0);
        }
    }

    #[tokio::test]
    async fn test_run_address_check_without_a_kept_address_touches_nothing() {
        let ec2 = FakeEc2(Err("must not be read".to_string()));
        let addresses = FakeAddresses::free();
        let mut env = env();
        env.allocation_id = String::new();
        // 08:46 is inside the window; 09:31 (04:01 UTC) is a permission-test run.
        for now in [ist(8, 46), ist(9, 31)] {
            let out = run_address_check(&env, &ec2, &no_param(), &addresses, now)
                .await
                .expect("quiet");
            assert_eq!(out["decision"], json!("no_kept_address"));
        }
        assert_eq!((addresses.attaches.get(), addresses.tests.get()), (0, 0));
    }

    #[tokio::test]
    async fn test_a_needed_attach_that_failed_is_an_error() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        let mut addresses = FakeAddresses::free();
        addresses.reply = Err("UnauthorizedOperation".to_string());
        addresses.lands = false;
        let err = run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 46))
            .await
            .expect_err("must page through the errors alarm");
        assert!(err.contains("UnauthorizedOperation"), "{err}");

        // Accepted, but the read-back shows it did not land.
        let mut addresses = FakeAddresses::free();
        addresses.lands = false;
        assert!(
            run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 46))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_a_lost_reply_whose_attach_landed_is_a_success() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        let mut addresses = FakeAddresses::free();
        addresses.reply = Err("timed out".to_string());
        let out = run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 46))
            .await
            .expect("it landed");
        assert_eq!(out["attached"], json!(true));
    }

    #[test]
    fn test_is_first_run_of_day_is_the_0831_run_with_its_retries() {
        for (h, m, first) in [
            (8, 29, false),
            (8, 30, true),
            (8, 31, true),
            (8, 34, true),
            (8, 35, false),
            (8, 36, false),
            (8, 46, false),
            (9, 31, false),
            (20, 31, false),
        ] {
            assert_eq!(is_first_run_of_day(ist(h, m)), first, "{h}:{m}");
        }
    }

    /// 2026-12-24: an error in every run would hold `start-watchdog-errors` in
    /// ALARM from 08:31 to 19:26, and a server that never started at 08:45
    /// could not page.
    #[tokio::test]
    async fn test_an_address_held_elsewhere_is_an_error_once_a_day_and_never_taken() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 25)))));
        let addresses = FakeAddresses::free();
        *addresses.kept.borrow_mut() = Ok(Some(on("i-0other")));
        let mut errors = Vec::new();
        for run in 0..132 {
            let now = ist(8, 31) + Duration::minutes(5 * run);
            match run_address_check(&env(), &ec2, &no_param(), &addresses, now).await {
                Ok(out) => assert_eq!(out["decision"], json!("held_elsewhere")),
                Err(_) => errors.push(now),
            }
        }
        assert_eq!(errors, [ist(8, 31)]);
        assert_eq!(addresses.attaches.get(), 0);
    }

    #[tokio::test]
    async fn test_a_failed_read_is_an_error_only_in_the_morning_window() {
        let addresses = FakeAddresses::free();
        for ec2 in [FakeEc2(Err("throttled".to_string())), FakeEc2(Ok(None))] {
            assert!(
                run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 46))
                    .await
                    .is_err()
            );
            assert!(
                run_address_check(&env(), &ec2, &no_param(), &addresses, ist(11, 46))
                    .await
                    .is_ok()
            );
        }
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 30)))));
        for kept in [Err("throttled".to_string()), Ok(None)] {
            *addresses.kept.borrow_mut() = kept;
            assert!(
                run_address_check(&env(), &ec2, &no_param(), &addresses, ist(8, 46))
                    .await
                    .is_err()
            );
            assert!(
                run_address_check(&env(), &ec2, &no_param(), &addresses, ist(11, 46))
                    .await
                    .is_ok()
            );
        }
        assert_eq!(addresses.attaches.get(), 0);
    }

    #[tokio::test]
    async fn test_the_permission_test_runs_once_an_hour_whatever_the_state() {
        let mut stopped = up(ist(8, 30));
        stopped.state = "stopped".to_string();
        let ec2 = FakeEc2(Ok(Some(stopped)));
        let addresses = FakeAddresses::free();
        for run in 0..12 {
            run_address_check(
                &env(),
                &ec2,
                &no_param(),
                &addresses,
                // 1, 6, 11 ... 56 past the UTC hour, as the rule fires.
                ist(17, 31) + Duration::minutes(5 * run),
            )
            .await
            .expect("quiet");
        }
        assert_eq!((addresses.attaches.get(), addresses.tests.get()), (0, 1));
    }

    #[tokio::test]
    async fn test_a_refused_permission_is_an_error_once_a_day_and_an_unknown_answer_never() {
        let ec2 = FakeEc2(Ok(Some(up(ist(8, 25)))));
        for (permission, want) in [
            (PermissionTest::Refused("no".to_string()), vec![ist(8, 31)]),
            (PermissionTest::Unproven("throttled".to_string()), vec![]),
        ] {
            let mut addresses = FakeAddresses::free();
            addresses.permission = permission;
            *addresses.kept.borrow_mut() = Ok(Some(on(SERVER)));
            let mut errors = Vec::new();
            for run in 0..132 {
                let now = ist(8, 31) + Duration::minutes(5 * run);
                if run_address_check(&env(), &ec2, &no_param(), &addresses, now)
                    .await
                    .is_err()
                {
                    errors.push(now);
                }
            }
            assert_eq!(errors, want);
            assert_eq!(addresses.tests.get(), 11, "still tested every hour");
        }
    }

    #[test]
    fn test_in_proof_window_is_a_trading_morning_only() {
        assert!(in_proof_window(ist(8, 46)));
        assert!(!in_proof_window(ist(8, 43)));
        assert!(in_proof_window(ist(8, 57)));
        assert!(!in_proof_window(ist(8, 58)));
        assert!(!in_proof_window(ist_on(25, 8, 46)), "holiday");
        assert!(!in_proof_window(ist_on(27, 8, 46)), "Sunday");
    }

    #[test]
    fn test_classify_permission_test_reads_the_dry_run_codes() {
        let t = || "text".to_string();
        assert_eq!(
            classify_permission_test(Some("DryRunOperation"), t()),
            PermissionTest::Permitted
        );
        assert_eq!(
            classify_permission_test(Some("UnauthorizedOperation"), t()),
            PermissionTest::Refused(t())
        );
        // The code leads the logged text: the runbook has the reader look it up.
        for (code, logged) in [
            (None, "no code: text"),
            (Some("RequestLimitExceeded"), "RequestLimitExceeded: text"),
            (
                Some("Resource.AlreadyAssociated"),
                "Resource.AlreadyAssociated: text",
            ),
        ] {
            assert_eq!(
                classify_permission_test(code, t()),
                PermissionTest::Unproven(logged.to_string())
            );
        }
    }

    #[test]
    fn test_from_lookup_trims_and_defaults() {
        let got = AddressEnv::from_lookup(|k| match k {
            "EC2_INSTANCE_ID" => Some(" i-0server ".to_string()),
            KEPT_EIP_ALLOCATION_ID_ENV => Some("eipalloc-0kept".to_string()),
            _ => None,
        });
        assert_eq!(got, env());
        assert_eq!(
            AddressEnv::from_lookup(|_| None).allocation_id,
            "",
            "an unset address turns the check off"
        );
        let named = AddressEnv::from_lookup(|k| {
            (k == FEED_ADDRESS_PARAM_ENV).then(|| "/tickvault/dev/x".to_string())
        });
        assert_eq!(named.status_param, "/tickvault/dev/x");
    }

    // ---- the live client, against a loopback EC2 --------------------------

    use crate::test_support::{
        LoopbackRequest, LoopbackResponse, ec2_error, loopback_sdk_config, recorded,
        start_loopback_aws,
    };

    async fn sdk(
        responder: impl Fn(&LoopbackRequest) -> LoopbackResponse + Send + Sync + 'static,
    ) -> (
        SdkAddresses,
        std::sync::Arc<std::sync::Mutex<Vec<LoopbackRequest>>>,
    ) {
        let (endpoint, requests) = start_loopback_aws(responder).await;
        let config = loopback_sdk_config(&endpoint).await;
        (
            SdkAddresses::new(aws_sdk_ec2::Client::new(&config)),
            requests,
        )
    }

    fn describe_reply(item: &str) -> LoopbackResponse {
        LoopbackResponse::xml(
            200,
            format!(
                "<DescribeAddressesResponse xmlns=\"http://ec2.amazonaws.com/doc/2016-11-15/\"><requestId>r</requestId><addressesSet>{item}</addressesSet></DescribeAddressesResponse>"
            ),
        )
    }

    #[tokio::test]
    async fn test_sdk_describe_kept_reads_every_shape() {
        let (sdk, requests) = sdk(|_| {
            describe_reply(
                "<item><publicIp>203.0.113.9</publicIp><allocationId>eipalloc-0kept</allocationId><associationId>eipassoc-1</associationId><instanceId>i-0server</instanceId><networkInterfaceId>eni-1</networkInterfaceId></item>",
            )
        })
        .await;
        assert_eq!(sdk.describe_kept(KEPT).await, Ok(Some(on(SERVER))));
        assert_eq!(
            recorded(&requests)[0]
                .form_value("AllocationId.1")
                .as_deref(),
            Some(KEPT)
        );

        // An idle address comes back with an empty instance id.
        let (sdk, _) = self::sdk(|_| {
            describe_reply("<item><allocationId>eipalloc-0kept</allocationId><instanceId/></item>")
        })
        .await;
        assert_eq!(
            sdk.describe_kept(KEPT).await,
            Ok(Some(KeptAddress::default()))
        );
        let (sdk, _) = self::sdk(|_| describe_reply("")).await;
        assert_eq!(sdk.describe_kept(KEPT).await, Ok(None));
        let (sdk, _) = self::sdk(|_| ec2_error("InvalidAllocationID.NotFound", "gone")).await;
        assert!(sdk.describe_kept(KEPT).await.is_err());
    }

    #[tokio::test]
    async fn test_sdk_associate_never_takes_an_address_over() {
        let (sdk, requests) = sdk(|req| {
            if req.form_value("DryRun").as_deref() == Some("true") {
                return ec2_error("DryRunOperation", "Request would have succeeded");
            }
            LoopbackResponse::xml(
                200,
                "<AssociateAddressResponse xmlns=\"http://ec2.amazonaws.com/doc/2016-11-15/\"><requestId>r</requestId><return>true</return><associationId>eipassoc-9</associationId></AssociateAddressResponse>",
            )
        })
        .await;
        assert_eq!(
            sdk.test_permission(KEPT, SERVER).await,
            PermissionTest::Permitted
        );
        assert_eq!(sdk.associate(KEPT, SERVER).await, Ok(()));
        let seen = recorded(&requests);
        assert_eq!(seen.len(), 2);
        for request in &seen {
            assert_eq!(request.query_action().as_deref(), Some("AssociateAddress"));
            assert_eq!(request.form_value("AllocationId").as_deref(), Some(KEPT));
            assert_eq!(request.form_value("InstanceId").as_deref(), Some(SERVER));
            assert_eq!(
                request.form_value("AllowReassociation").as_deref(),
                Some("false")
            );
        }
        assert_eq!(seen[0].form_value("DryRun").as_deref(), Some("true"));
        assert_eq!(seen[1].form_value("DryRun"), None);

        let (sdk, _) = self::sdk(|_| ec2_error("UnauthorizedOperation", "denied")).await;
        assert!(matches!(
            sdk.test_permission(KEPT, SERVER).await,
            PermissionTest::Refused(_)
        ));
        assert!(sdk.associate(KEPT, SERVER).await.is_err());
    }
}
