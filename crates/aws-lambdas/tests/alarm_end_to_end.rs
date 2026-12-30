//! One coded error, from the line the app writes to the words on the phone.
//!
//! `crates/app/tests/observability_chain_e2e.rs` stops at the summary file on
//! disk. This follows the other road, the one that wakes the owner:
//!
//! ```text
//! tracing::error!(code = ...)            the JSON layer main.rs uses
//!   -> a CloudWatch log filter            the pattern text in terraform
//!   -> the filter's group -> its alarm    the two maps in error-code-alarms.tf
//!   -> SNS -> fold_records                the Lambda's own formatter
//!   -> the Telegram text
//! ```
//!
//! HONEST LIMITS: the filter language is read by the small evaluator below,
//! which knows the operators these patterns use and stops on any other; AWS's
//! own evaluator is not run. Nothing here proves that the log agent ships the
//! line, or that SNS and Telegram deliver it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tickvault_aws_lambdas::telegram_webhook::{ALARM_PHRASES, fold_records};

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

// ---------------------------------------------------------------- terraform

/// The value of `name = "..."` on one line, unescaped.
fn quoted(line: &str, name: &str) -> Option<String> {
    let rest = line.trim().strip_prefix(name)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            _ => out.push(c),
        }
    }
    None
}

/// The entries of `local.<map>`: key to the lines of its block.
fn map_entries<'a>(tf: &'a str, map: &str) -> BTreeMap<&'a str, Vec<&'a str>> {
    let start = format!("\n  {map} = {{\n");
    let (_, body) = tf.split_once(&start).unwrap_or_else(|| panic!("no {map}"));
    let (body, _) = body.split_once("\n  }\n").expect("map end");
    let mut out: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut key = None;
    for line in body.lines() {
        if let Some(k) = line
            .strip_prefix("    \"")
            .and_then(|l| l.strip_suffix("\" = {"))
        {
            key = Some(k);
            out.insert(k, Vec::new());
        } else if let Some(k) = key {
            out.entry(k).or_default().push(line);
        }
    }
    out
}

fn field(lines: &[&str], name: &str) -> String {
    lines
        .iter()
        .find_map(|l| quoted(l, name))
        .unwrap_or_else(|| panic!("no {name} in {lines:?}"))
}

struct Filter {
    key: String,
    pattern: String,
    /// The alarm its metric feeds, without `tv-<env>-`.
    alarm: String,
}

/// Every coded-error filter with the alarm it feeds.
fn filters(tf: &str) -> Vec<Filter> {
    let alarm_of: BTreeMap<String, String> = map_entries(tf, "error_code_alarm_groups")
        .into_iter()
        .map(|(key, lines)| {
            assert!(
                lines
                    .iter()
                    .any(|l| l.split_whitespace().eq(["threshold", "=", "1"])),
                "{key}: one matching line must be enough"
            );
            (field(&lines, "group"), format!("errcode-{key}"))
        })
        .collect();
    let alarm = |group: &str| {
        alarm_of
            .get(group)
            .unwrap_or_else(|| panic!("group {group} feeds no alarm"))
            .clone()
    };
    let mut out: Vec<Filter> = map_entries(tf, "error_code_alerts")
        .into_iter()
        .map(|(key, lines)| Filter {
            key: key.to_string(),
            pattern: field(&lines, "pattern"),
            alarm: alarm(&field(&lines, "group")),
        })
        .collect();
    // The one filter written as its own resource.
    let (_, body) = tf
        .split_once("resource \"aws_cloudwatch_log_metric_filter\" \"hot_path_02\" {")
        .expect("the HOT-PATH-02 filter");
    let lines: Vec<&str> = body.split("\n}\n").next().unwrap().lines().collect();
    let metric = lines
        .iter()
        .filter_map(|l| quoted(l, "name"))
        .find_map(|n| n.strip_prefix("tv_errcode_group_").map(str::to_string))
        .expect("its metric");
    out.push(Filter {
        key: "hot-path-02".to_string(),
        pattern: field(&lines, "pattern"),
        alarm: alarm(&metric),
    });
    out
}

// --------------------------------------------------- the filter language

fn tokens(pattern: &str) -> Vec<String> {
    let c: Vec<char> = pattern.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let start = i;
        match c[i] {
            ' ' => {
                i += 1;
                continue;
            }
            '"' => {
                i += 1;
                while c[i] != '"' {
                    i += 1;
                }
                i += 1;
            }
            '(' | ')' | '=' => i += 1,
            '&' | '|' | '!' | '>' | '<' => {
                i += 1;
                if matches!(c.get(i), Some('&' | '|' | '=')) {
                    i += 1;
                }
            }
            _ => {
                while i < c.len() && !" ()=!&|<>\"".contains(c[i]) {
                    i += 1;
                }
            }
        }
        out.push(c[start..i].iter().collect());
    }
    out
}

/// True when CloudWatch's JSON filter `pattern` matches `line`. A comparison
/// on a field the line does not have is false. Stops on an unknown operator.
fn matches(pattern: &str, line: &Value) -> bool {
    let inner = pattern
        .trim()
        .strip_prefix('{')
        .and_then(|p| p.strip_suffix('}'))
        .unwrap_or_else(|| panic!("not a JSON filter: {pattern}"));
    let t = tokens(inner);
    let mut at = 0;
    let verdict = any_of(&t, &mut at, line);
    assert_eq!(at, t.len(), "unread filter text: {:?}", &t[at..]);
    verdict
}

fn any_of(t: &[String], at: &mut usize, line: &Value) -> bool {
    let mut verdict = all_of(t, at, line);
    while t.get(*at).is_some_and(|x| x == "||") {
        *at += 1;
        verdict |= all_of(t, at, line);
    }
    verdict
}

fn all_of(t: &[String], at: &mut usize, line: &Value) -> bool {
    let mut verdict = one(t, at, line);
    while t.get(*at).is_some_and(|x| x == "&&") {
        *at += 1;
        verdict &= one(t, at, line);
    }
    verdict
}

fn one(t: &[String], at: &mut usize, line: &Value) -> bool {
    let mut next = || {
        *at += 1;
        t.get(*at - 1).map_or("", String::as_str)
    };
    let first = next();
    if first == "(" {
        let verdict = any_of(t, at, line);
        assert_eq!(t.get(*at).map(String::as_str), Some(")"));
        *at += 1;
        return verdict;
    }
    let path = first
        .strip_prefix("$.")
        .unwrap_or_else(|| panic!("unknown filter term {first}"));
    let value = path.split('.').try_fold(line, |v, key| v.get(key));
    match next() {
        "NOT" => {
            assert_eq!(next(), "EXISTS");
            value.is_none()
        }
        "IS" => match next() {
            "FALSE" => value == Some(&Value::Bool(false)),
            "TRUE" => value == Some(&Value::Bool(true)),
            other => panic!("unknown filter operator IS {other}"),
        },
        op @ ("=" | "!=") => {
            let want = next();
            let equal = |v: &Value| match want {
                "*" => true,
                _ => v.as_str() == Some(want.trim_matches('"')),
            };
            value.is_some_and(|v| equal(v) == (op == "="))
        }
        other => panic!("unknown filter operator {other}"),
    }
}

// ------------------------------------------------------- the line on disk

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        held.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What a line can carry that a filter reads.
#[derive(Clone, Copy, Default)]
struct Coded {
    code: &'static str,
    source: Option<&'static str>,
    cooldown_skip: Option<bool>,
}

fn coded(code: &'static str) -> Coded {
    Coded {
        code,
        ..Coded::default()
    }
}

/// The line `errors.jsonl` holds for `tracing::error!` with these fields: the
/// layer settings are the ones main.rs uses (checked below).
fn error_line(e: Coded) -> Value {
    let lines = Lines::default();
    let writer = lines.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_current_span(true)
        .with_span_list(false)
        .with_target(true)
        .with_file(true)
        .with_line_number(true)
        .with_thread_ids(true)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(
            code = e.code,
            source = e.source,
            cooldown_skip = e.cooldown_skip,
            "something went wrong"
        );
    });
    let held = lines.0.lock().unwrap_or_else(PoisonError::into_inner);
    let text = std::str::from_utf8(&held).unwrap();
    assert_eq!(text.lines().count(), 1, "one line per error: {text}");
    serde_json::from_str(text).unwrap()
}

/// Tracing caches "nobody listens" for a call site when only one subscriber
/// has ever existed, so a second inert one is kept for the whole process.
fn keep_call_sites_awake() {
    static KEEP: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}

/// Keys of the filters `line` trips.
fn tripped<'a>(filters: &'a [Filter], line: &Value) -> Vec<&'a Filter> {
    filters
        .iter()
        .filter(|f| matches(&f.pattern, line))
        .collect()
}

fn alarms_tf() -> String {
    repo_file("deploy/aws/terraform/error-code-alarms.tf")
}

/// Per filter: the error that must trip it and the alarm it must raise,
/// written by hand so the terraform is checked against something else.
/// Quote 73 (2026-12-30, 10-alarm CloudWatch Free Tier): all 21 coded-error
/// filters remain live; `proc-01` routes to `errcode-proc-01` and all other
/// 20 coded-error filters route to the unified `errcode-data-loss` alarm.
fn pages() -> Vec<(&'static str, Coded, &'static str)> {
    let with = |code, source| Coded {
        source: Some(source),
        ..coded(code)
    };
    vec![
        ("dh-901", coded("DH-901"), "errcode-data-loss"),
        ("auth-gap-04", coded("AUTH-GAP-04"), "errcode-data-loss"),
        (
            "storage-gap-05",
            coded("STORAGE-GAP-05"),
            "errcode-data-loss",
        ),
        ("proc-01", coded("PROC-01"), "errcode-proc-01"),
        (
            "aggregator-drop-01",
            coded("AGGREGATOR-DROP-01"),
            "errcode-data-loss",
        ),
        ("hot-path-02", coded("HOT-PATH-02"), "errcode-data-loss"),
        ("ws-spill-01", coded("WS-SPILL-01"), "errcode-data-loss"),
        ("ws-spill-02", coded("WS-SPILL-02"), "errcode-data-loss"),
        (
            "aggregator-stall-01",
            coded("AGGREGATOR-STALL-01"),
            "errcode-data-loss",
        ),
        (
            "hot-path-stall-01",
            coded("HOT-PATH-STALL-01"),
            "errcode-data-loss",
        ),
        ("clock-skew-01", coded("CLOCK-SKEW-01"), "errcode-data-loss"),
        (
            "dhan-feed-time-01",
            coded("DHAN-FEED-TIME-01"),
            "errcode-data-loss",
        ),
        ("risk-gap-03", coded("RISK-GAP-03"), "errcode-data-loss"),
        (
            "auth-gap-05-remint-failed",
            Coded {
                cooldown_skip: Some(false),
                ..coded("AUTH-GAP-05")
            },
            "errcode-data-loss",
        ),
        ("boot-02", coded("BOOT-02"), "errcode-data-loss"),
        ("boot-03", coded("BOOT-03"), "errcode-data-loss"),
        (
            "oms-gap-06",
            with("OMS-GAP-06", "runtime_respawn"),
            "errcode-data-loss",
        ),
        (
            "ws-gap-03-universe-collapse",
            with("WS-GAP-03", "fell_back_to_indices"),
            "errcode-data-loss",
        ),
        (
            "ws-gap-03-xverify-vacuous",
            with("WS-GAP-03", "xverify_vacuous"),
            "errcode-data-loss",
        ),
        (
            "ws-gap-03-xverify-failed",
            with("WS-GAP-03", "xverify_failed"),
            "errcode-data-loss",
        ),
        (
            "ws-gap-03-xverify-diverged",
            with("WS-GAP-03", "xverify_diverged"),
            "errcode-data-loss",
        ),
    ]
}

#[test]
fn every_paged_error_reaches_the_phone_in_plain_words() {
    keep_call_sites_awake();
    let filters = filters(&alarms_tf());
    let pages = pages();
    assert_eq!(
        filters
            .iter()
            .map(|f| f.key.as_str())
            .collect::<BTreeSet<_>>(),
        pages.iter().map(|(k, ..)| *k).collect::<BTreeSet<_>>(),
        "every coded-error filter needs a row in pages(), and every row a filter"
    );
    for (key, error, alarm) in pages {
        let line = error_line(error);
        let hit = tripped(&filters, &line);
        assert_eq!(
            hit.iter().map(|f| f.key.as_str()).collect::<Vec<_>>(),
            [key],
            "{line}"
        );
        assert_eq!(hit[0].alarm, alarm, "{key}");

        // What SNS hands the Lambda when that alarm goes off.
        let record = json!({"Sns": {
            "Subject": format!("ALARM: \"tv-prod-{alarm}\""),
            "Message": json!({
                "AlarmName": format!("tv-prod-{alarm}"),
                "NewStateValue": "ALARM",
                "NewStateReason": "Threshold Crossed: 1 datapoint [1.0]",
                "StateChangeTime": "2026-12-24T04:31:12.345+0000",
            }).to_string(),
        }});
        let texts = fold_records(&[record], 1_000_000.0, &mut HashMap::new());
        let phrase = ALARM_PHRASES
            .iter()
            .find(|(k, _)| *k == alarm)
            .unwrap_or_else(|| panic!("{alarm} has no words"))
            .1;
        assert_eq!(texts, [format!("🆘 {phrase}\n10:01 AM IST")], "{key}");
        assert!(!texts[0].contains(error.code), "{key}: {}", texts[0]);
    }
}

/// Lines that must stay quiet, each beside the one that pages.
#[test]
fn lines_that_must_not_page_trip_no_filter() {
    keep_call_sites_awake();
    let filters = filters(&alarms_tf());
    for quiet in [
        // The rows were saved to disk and go in later.
        Coded {
            source: Some("rescued_to_spill"),
            ..coded("HOT-PATH-02")
        },
        // The renewal was only put off.
        Coded {
            cooldown_skip: Some(true),
            ..coded("AUTH-GAP-05")
        },
        Coded {
            source: Some("another_source"),
            ..coded("OMS-GAP-06")
        },
        coded("WS-GAP-03"),
        coded("WS-GAP-10"),
        coded("DH-9010"),
    ] {
        let line = error_line(quiet);
        assert!(tripped(&filters, &line).is_empty(), "{line}");
    }
    // The planned and shrinking replay notices are warnings on purpose.
    let mut warning = error_line(coded("WS-SPILL-01"));
    assert_eq!(tripped(&filters, &warning).len(), 1);
    warning["level"] = json!("WARN");
    assert!(tripped(&filters, &warning).is_empty());
    // The app log nests its fields, so it can never page a second time.
    let nested = json!({"level": "ERROR", "fields": {"code": "WS-SPILL-01"}});
    assert!(tripped(&filters, &nested).is_empty());
}

/// The evaluator can say both yes and no for each operator it knows.
#[test]
fn the_filter_evaluator_bites() {
    let line = json!({"a": "X", "off": false, "n": {"b": "Y"}});
    for (pattern, want) in [
        ("{ $.a = \"X\" }", true),
        ("{ $.a = \"x\" }", false),
        ("{ $.a != \"X\" }", false),
        ("{ $.a != \"Z\" }", true),
        ("{ $.gone != \"Z\" }", false),
        ("{ $.gone NOT EXISTS }", true),
        ("{ $.a NOT EXISTS }", false),
        ("{ $.off IS FALSE }", true),
        ("{ $.a IS FALSE }", false),
        ("{ $.n.b = * }", true),
        ("{ $.n.c = * }", false),
        // `&&` binds tighter than `||`; brackets change that.
        ("{ $.a = \"X\" || $.a = \"X\" && $.gone = * }", true),
        ("{ ($.a = \"X\" || $.a = \"X\") && $.gone = * }", false),
    ] {
        assert_eq!(matches(pattern, &line), want, "{pattern}");
    }
}

/// The three joints no log line can show: the layer settings above are
/// main.rs's, the alarms go to the topic, and the topic feeds the Lambda.
#[test]
fn the_layer_and_the_topic_are_the_ones_production_uses() {
    let main = repo_file("crates/app/src/main.rs");
    let (_, layer) = main
        .split_once("register_log_drop_counter(\"errors_jsonl\", &writer);")
        .expect("the errors.jsonl layer");
    let (layer, _) = layer
        .split_once(".with_writer(writer)")
        .expect("its writer");
    let calls: Vec<&str> = layer
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('.'))
        .collect();
    assert_eq!(
        calls,
        [
            ".json()",
            ".flatten_event(true)",
            ".with_current_span(true)",
            ".with_span_list(false)",
            ".with_target(true)",
            ".with_file(true)",
            ".with_line_number(true)",
            ".with_thread_ids(true)",
        ],
        "error_line() must build the line with the same settings"
    );
    let tf = alarms_tf();
    let (_, alarm) = tf
        .split_once("resource \"aws_cloudwatch_metric_alarm\" \"error_code\" {")
        .expect("the alarm");
    let alarm = alarm.split("\n}\n").next().unwrap();
    for wired in [
        "\"tv-${var.environment}-errcode-${each.key}\"",
        "\"tv_errcode_group_${each.value.group}\"",
        "local.app_alarm_actions",
    ] {
        assert!(alarm.contains(wired), "the alarm lost {wired}");
    }
    let shared = repo_file("deploy/aws/terraform/app-alarms.tf");
    assert!(shared.contains("app_alarm_actions = [aws_sns_topic.tv_alerts.arn]"));
    let webhook = repo_file("deploy/aws/terraform/telegram-webhook-lambda.tf");
    assert!(webhook.contains("topic_arn = aws_sns_topic.tv_alerts.arn"));
}
