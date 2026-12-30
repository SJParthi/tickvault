//! Every EMF-selected LOSS series must be seeded, workspace-wide.
//!
//! # Why a second seeding guard exists beside `loss_series_seeding_guard`
//!
//! That guard is exact and narrow: it names two registration functions and
//! asserts what they seed. It is the right shape for the two paths it covers
//! and it cannot see a counter anywhere else in the workspace.
//!
//! On 2026-09-05 a sweep asked the wider question — *which shipped loss series
//! are unseeded ANYWHERE?* — and the answer took five attempts to get right.
//! Each attempt was wrong in the same direction: it reported counters as
//! unseeded that were, in fact, seeded through a mechanism the scan could not
//! follow.
//!
//! | attempt | missed because |
//! |---|---|
//! | 1 | matched `counter!("literal")`; the house declares names as `const` and uses the identifier |
//! | 2 | matched one line; a seed formatted across lines was invisible |
//! | 3 | resolved the const; a handle stored in a struct field is seeded on the FIELD, not at the macro |
//! | 4 | followed the field; an ARRAY of handles is seeded in a loop over an index |
//! | 5 | followed arrays; a per-label seed loop (`for reason in [...]`) sits far from the increment |
//!
//! Thirteen names survived attempt one. Three survived all five. The other ten
//! were already correct, and reporting them would have sent the next reader to
//! rebuild ten things that work — the cost this repository has recorded before
//! under stale rows that manufacture false findings.
//!
//! So the point of this test is not only to catch an unseeded counter. It is
//! to make the RESOLUTION reusable, so the next sweep does not repeat five
//! wrong answers before reaching the true one.
//!
//! # Why seeding matters at all
//!
//! The CloudWatch agent computes a counter as the DELTA between consecutive
//! samples and drops the first sample of a series it has never seen. A counter
//! that is never incremented is therefore never registered, never published
//! and never plotted — and an ABSENT series is indistinguishable from a
//! healthy zero one. A loss counter is rare BY DESIGN, so without a seed its
//! first episode — the one it exists for — publishes nothing.
//!
//! Measured cost of exactly this, 2026-08-28: `tv_depth_rows_dropped_total`
//! read 104,540 while its rescue discriminator had no series at all, so
//! whether those rows were saved or lost is unanswerable for that session and
//! always will be.
//!
//! # What this does NOT claim
//!
//! It is a static scan, not dataflow. It resolves the four shapes the house
//! actually uses; a fifth shape invented later could pass unseen. The failure
//! direction is stated plainly because it is the unusual one: a NEW seeding
//! style produces a FALSE ALARM here, not a silent miss — the test names the
//! counter and a human confirms. That is the safe direction for a guard whose
//! whole subject is things that are invisible when absent.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("cannot canonicalize repo root")
}

/// Words that make a metric a LOSS series — something went missing, was
/// refused, or was given up on. Deliberately broad: a false inclusion costs
/// one seed line, a false exclusion costs an invisible episode.
const LOSS_WORDS: &[&str] = &[
    "dropped",
    "lost",
    "refused",
    "failed",
    "discard",
    "reject",
    "unapplied",
    "unlanded",
    "skipped",
    "exhaust",
    "abandon",
];

/// Every production `.rs` file under `crates/*/src`, with its text.
fn production_sources() -> Vec<(PathBuf, String)> {
    let root = repo_root();
    let mut out = Vec::new();
    let crates = std::fs::read_dir(root.join("crates")).expect("crates/ must be readable");
    for entry in crates.flatten() {
        let src = entry.path().join("src");
        if src.is_dir() {
            collect_rs(&src, &mut out);
        }
    }
    assert!(
        out.len() > 100,
        "found only {} production sources — the walker is broken and every \
         assertion below would pass vacuously",
        out.len()
    );
    out
}

fn collect_rs(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            // Lossy: one invalid byte must not remove a whole file from the
            // scan. U+FFFD matches nothing, every valid byte around it is
            // still read.
            let bytes = std::fs::read(&path).expect("listed file must be readable");
            out.push((path, String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
}

/// Core local-`/metrics` loss counters whose boot-seeding stays policed under
/// Quote 73 (2026-12-30, 10-alarm Free Tier) even after their `/metrics` log
/// filters left CloudWatch, so local `/metrics` AND any future re-enabled
/// filter never hit the first-sample delta blind spot.
const CORE_LOCAL_LOSS_COUNTERS: &[&str] = &[
    "tv_ticks_dropped_total",
    "tv_ticks_lost_total",
    "tv_dhan_ws_wal_dropped_total",
    "tv_depth_rows_dropped_total",
    "tv_ilp_rows_discarded_total",
    "tv_seal_writer_drain_dropped_total",
    "tv_log_lines_dropped_total",
    "tv_order_audit_chain_lost_total",
];

/// Every metric name that reaches CloudWatch — via the EMF gauge selector
/// (`cloudwatch-agent.json`, exact 3 live gauges under Quote 73) OR any
/// remaining sparse `> 0` `/metrics` log metric filter in Terraform — PLUS
/// `CORE_LOCAL_LOSS_COUNTERS` so the workspace-wide seeding sweep stays
/// strictly non-vacuous under the Free-Tier alarm trim.
fn emf_selected() -> BTreeSet<String> {
    let root = repo_root();
    let mut names = BTreeSet::new();

    // 1. Always-on EMF gauges from cloudwatch-agent.json (exact 3 under Quote 73).
    let agent_body = std::fs::read_to_string(root.join("deploy/aws/cloudwatch-agent.json"))
        .expect("the EMF selector must be readable");
    for chunk in agent_body.split("tv_").skip(1) {
        let end = chunk
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(chunk.len());
        names.insert(format!("tv_{}", &chunk[..end]));
    }
    assert_eq!(
        names.len(),
        3,
        "Quote 73 locks cloudwatch-agent.json to exact 3 EMF gauges (got {names:?})"
    );

    // 2. Any live sparse `> 0` /metrics log-filter counters remaining in Terraform.
    for rel in [
        "deploy/aws/terraform/live-lane-alarms.tf",
        "deploy/aws/terraform/loss-and-retention-alarms.tf",
        "deploy/aws/terraform/seal-drop-alarm.tf",
        "deploy/aws/terraform/data-at-risk-alarms.tf",
        "deploy/aws/terraform/order-side-alarms.tf",
        "deploy/aws/terraform/auth-failed-alarm.tf",
        "deploy/aws/terraform/telegram-drop-alarm.tf",
    ] {
        let Ok(body) = std::fs::read_to_string(root.join(rel)) else {
            continue;
        };
        for line in body.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(at) = trimmed.find("suffix") {
                let before_ok = at == 0
                    || !trimmed[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
                if before_ok {
                    let after = trimmed[at + "suffix".len()..].trim_start();
                    if let Some(after) = after.strip_prefix('=')
                        && let Some(inner) = after.trim_start().strip_prefix('"')
                        && let Some(suffix) = inner.split('"').next()
                        && !suffix.is_empty()
                    {
                        names.insert(format!("tv_{suffix}"));
                    }
                }
            }
            if let Some(at) = trimmed.find("counter") {
                let after = trimmed[at + "counter".len()..].trim_start();
                if let Some(after) = after.strip_prefix('=')
                    && let Some(inner) = after.trim_start().strip_prefix('"')
                    && let Some(name) = inner.split('"').next()
                    && name.starts_with("tv_")
                {
                    names.insert(name.to_owned());
                }
            }
            for chunk in trimmed.split("$.tv_").skip(1) {
                let end = chunk
                    .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
                    .unwrap_or(chunk.len());
                if end > 0 {
                    names.insert(format!("tv_{}", &chunk[..end]));
                }
            }
        }
    }

    // 3. Core local-/metrics loss counters still policed for zero-seeding.
    for core in CORE_LOCAL_LOSS_COUNTERS {
        names.insert((*core).to_owned());
    }

    assert!(
        names.len() >= 12,
        "parsed only {} seeded-sweep names — the parser is broken",
        names.len()
    );
    names
}

/// `metric name -> constant identifier`, for the house style that declares a
/// name once and uses the identifier everywhere. Attempt 1's blind spot.
fn const_idents(sources: &[(PathBuf, String)]) -> Vec<(String, String)> {
    let mut map = Vec::new();
    for (_, body) in sources {
        for line in body.lines() {
            let line = line.trim();
            let Some(rest) = line
                .strip_prefix("pub const ")
                .or(line.strip_prefix("const "))
            else {
                continue;
            };
            let Some((ident, tail)) = rest.split_once(": &str = \"") else {
                continue;
            };
            let Some((name, _)) = tail.split_once('"') else {
                continue;
            };
            if name.starts_with("tv_") {
                map.push((name.to_owned(), ident.to_owned()));
            }
        }
    }
    map
}

/// Is `metric` seeded anywhere in `body`, under any of the four house shapes?
///
/// `tokens` is every spelling the metric is referenced by: the quoted literal
/// and any constant identifier bound to it.
fn is_seeded_in(body: &str, tokens: &[String]) -> bool {
    for token in tokens {
        for idx in macro_sites(body, token) {
            let tail = &body[idx..];
            // Shape 1 — inline. The seed is on the same statement as the
            // macro. Bounded at the statement end so a LATER `.increment(0)`
            // on an unrelated counter cannot satisfy this one.
            let stmt_end = tail.find(";\n").map_or(tail.len(), |i| i + 1);
            if tail[..stmt_end].contains("increment(0)") {
                return true;
            }
            // Shapes 2-4 — a handle. Walk back to the binding this macro's
            // value is assigned to (`field: counter!(..)`, `let x = ..`) and
            // ask whether that binding is ever seeded in this file. Covers a
            // struct field, an array built by `.map`, and a per-label loop,
            // because all three seed through a NAME rather than at the macro.
            if let Some(binding) = binding_before(&body[..idx]) {
                let direct = format!("{binding}.increment(0)");
                let indexed = format!("{binding}[");
                if body.contains(&direct)
                    || body.match_indices(&indexed).any(|(i, _)| {
                        body[i..]
                            .split_once(".increment(0)")
                            .is_some_and(|(head, _)| !head.contains(';'))
                    })
                {
                    return true;
                }
            }
        }
    }

    // Shape 5 — the name reaches the macro through a PARAMETER.
    //
    // `OutOfWindowCounters::new(feed, TICK_OUT_OF_WINDOW_COUNTER, reasons)`
    // hands the metric name to a constructor that seeds EVERY handle it
    // builds. The macro inside that constructor reads `counter!(counter, ..)`
    // — its first argument is the parameter, not the name — so the metric
    // name never appears at a `counter!` site anywhere and shapes 1-4 are
    // structurally blind to it. That blindness is what this shape fixes; it
    // is not a new place to seed, it is a new way for the resolver to SEE an
    // existing seed.
    //
    // Two-part proof, because the second half is what stops this becoming a
    // rubber stamp for every counter that merely appears in the same file:
    //   1. the token is passed as an ARGUMENT to some call, and
    //   2. the callee is defined in these sources AND its body builds a
    //      counter from a bare identifier and seeds that handle.
    // A file with no generic seeding constructor cannot satisfy part 2.
    false
}

/// Shape 5, resolved ACROSS files.
///
/// Separate from `is_seeded_in` because the const and the generic constructor
/// legitimately live in different modules: `DEPTH_OUT_OF_WINDOW_COUNTER` is
/// declared in `depth_persistence.rs` and handed to `OutOfWindowCounters::new`,
/// which is defined in `tick_persistence.rs`. Shapes 1-4 stay per-file on
/// purpose — a binding name in one module must not satisfy a counter in
/// another — but a constructor crossing a module boundary is ordinary Rust,
/// so this shape gets the concatenated sources and nothing else does.
fn is_seeded_via_generic_ctor(all: &str, tokens: &[String]) -> bool {
    for token in tokens {
        for callee in callees_receiving(all, token) {
            if sources_define_a_seeding_ctor(all, &callee) {
                return true;
            }
        }
    }
    false
}

/// Callee names of every call that receives `token` as an argument.
///
/// Deliberately crude: walk back from the token to the nearest `(`, then take
/// the identifier path immediately before it. A path (`Type::new`) is reduced
/// to its last segment, which is what `fn NAME(` will spell.
fn callees_receiving(body: &str, token: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (idx, _) in body.match_indices(token) {
        let head = &body[..idx];
        // The token must sit inside an argument list, not at a `counter!`
        // site (shapes 1-4 own those) and not in its own const declaration.
        let Some(open) = head.rfind('(') else {
            continue;
        };
        if head[open..].contains(';') {
            continue;
        }
        let before = head[..open].trim_end();
        if before.ends_with('!') {
            continue;
        }
        let seg: String = before
            .chars()
            .rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if let Some(last) = seg.rsplit("::").next()
            && !last.is_empty()
        {
            out.push(last.to_owned());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// True when `body` defines `fn callee(..)` whose body builds a counter from a
/// bare identifier and seeds the resulting handle.
///
/// "Bare identifier" is the load-bearing part: `counter!("tv_x", ..)` is a
/// literal and belongs to shapes 1-4, whereas `counter!(counter, ..)` proves
/// the function seeds whatever NAME it is handed — which is exactly the
/// guarantee shape 5 needs.
fn sources_define_a_seeding_ctor(body: &str, callee: &str) -> bool {
    let needle = format!("fn {callee}(");
    // EVERY definition, not the first. `fn new(` is the most overloaded name in
    // this workspace, so stopping at the first match asks the wrong function
    // whether it seeds -- which is how this resolver reported a seeded counter
    // as unseeded on its first run.
    for (start, _) in body.match_indices(&needle) {
        let tail = &body[start..];
        // Bound the search to this function: the next close-brace that ends a
        // block at either column zero or one impl level of indent.
        let end = tail
            .find("\n    }")
            .or_else(|| tail.find("\n}"))
            .map_or(tail.len(), |i| i + 2);
        let f = &tail[..end];
        let Some(site) = f.find("counter!(") else {
            continue;
        };
        let after = &f[site + "counter!(".len()..];
        let first_arg = after.split([',', ')']).next().unwrap_or("").trim();
        let is_bare_ident = !first_arg.is_empty()
            && !first_arg.starts_with('"')
            && first_arg
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if is_bare_ident && f.contains("increment(0)") {
            return true;
        }
    }
    false
}

/// Byte offsets of every `counter!(` whose FIRST argument is `token`.
///
/// Written as a search for the token followed by a look-back, rather than a
/// search for `counter!(token`, because the house wraps a labelled macro
/// across lines:
///
/// ```text
/// metrics::counter!(
///     "tv_ticks_lost_total",
///     "ws_type" => t,
/// )
/// ```
///
/// so `counter!("tv_ticks_lost_total"` never appears contiguously. That was
/// the sixth wrong answer, and it produced four FALSE ALARMS on counters that
/// were correctly seeded — the failure this whole file exists to stop
/// repeating.
fn macro_sites(body: &str, token: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for (idx, _) in body.match_indices(token) {
        // A constant identifier must not match inside a longer one.
        if !token.starts_with('"') {
            let after_ok = body[idx + token.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
            let before_ok = body[..idx]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
            if !(after_ok && before_ok) {
                continue;
            }
        }
        let head = body[..idx].trim_end();
        if head.ends_with("counter!(") {
            out.push(head.len() - "counter!(".len());
        }
    }
    out
}

/// The identifier a `counter!` expression is being assigned to, if any:
/// the `x` in `x: metrics::counter!(..)`, `let x = metrics::counter!(..)`,
/// or `let x = WS_TYPES.map(|t| metrics::counter!(..))`.
fn binding_before(head: &str) -> Option<String> {
    // Look back a bounded distance so a binding on an unrelated earlier
    // statement cannot be picked up.
    let window = &head[head.len().saturating_sub(200)..];
    let last_line_start = window.rfind('\n').map_or(0, |i| i + 1);
    // The binding may be on an earlier line when the macro is wrapped, so
    // consider the last two lines.
    let two_lines_start = window[..last_line_start.saturating_sub(1)]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    for candidate in [&window[last_line_start..], &window[two_lines_start..]] {
        let trimmed = candidate.trim_start();
        let body = trimmed.strip_prefix("let ").unwrap_or(trimmed);
        let ident: String = body
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
            .collect();
        if ident.is_empty() {
            continue;
        }
        let after = body[ident.len()..].trim_start();
        // `::` is a PATH, not a binding. Without this, `metrics::counter!(..)`
        // resolves to a binding named `metrics` — which then "finds" a seed
        // anywhere in the file and passes every counter vacuously.
        if after.starts_with("::") {
            continue;
        }
        if after.starts_with(':') || after.starts_with('=') {
            return Some(ident);
        }
    }
    None
}

#[test]
fn every_emf_selected_loss_series_is_seeded() {
    let sources = production_sources();
    let idents = const_idents(&sources);
    let selected = emf_selected();

    let loss: Vec<&String> = selected
        .iter()
        .filter(|n| LOSS_WORDS.iter().any(|w| n.contains(w)))
        .collect();
    // Floor 30 -> 15 on 2026-11-11 (Quote 53); 15 -> 5 on 2026-12-03 (Quote-53
    // Tier-1+2 consolidation moved 23 counters onto free /metrics log filters,
    // leaving 7 loss-shaped EMF names, measured).
    assert!(
        loss.len() >= 5,
        "only {} loss-shaped EMF series found — the filter or the selector \
         parse is broken and this test would pass vacuously",
        loss.len()
    );

    let mut unseeded = Vec::new();
    for metric in loss {
        let mut tokens = vec![format!("\"{metric}\"")];
        for (name, ident) in &idents {
            if name == metric {
                tokens.push(ident.clone());
            }
        }
        // A gauge is published verbatim — there is no delta, so the
        // first-sample rule does not apply and a seed buys nothing.
        let is_gauge = sources.iter().any(|(_, b)| {
            tokens.iter().any(|t| {
                b.contains(&format!("gauge!({t}")) && !b.contains(&format!("counter!({t}"))
            })
        });
        if is_gauge {
            continue;
        }
        // Shapes 1-4 are per-file by design. Shape 5 is not: a generic seeding
        // constructor is ordinary Rust and may sit in another module, so it
        // alone gets the concatenated sources.
        let per_file = sources.iter().any(|(_, b)| is_seeded_in(b, &tokens));
        let cross_file = || {
            let all = sources
                .iter()
                .map(|(_, b)| b.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            is_seeded_via_generic_ctor(&all, &tokens)
        };
        if !per_file && !cross_file() {
            unseeded.push(metric.clone());
        }
    }

    assert!(
        unseeded.is_empty(),
        "UNSEEDED LOSS SERIES: {unseeded:?}\n\n\
         Each of these ships to CloudWatch and is incremented only when \
         something is lost. The agent computes a counter as the delta between \
         samples and DROPS the first sample of a series it has never seen, so \
         an unseeded counter publishes nothing on its first episode — the one \
         it exists for.\n\n\
         Add `metrics::counter!(<name>).increment(0);` in the registration \
         function, constructor or loop that owns it, beside its siblings.\n\n\
         If you added a NEW seeding style, this test cannot follow it yet: \
         extend `is_seeded_in`, do not exempt the counter."
    );
}

#[test]
fn the_resolver_follows_all_four_house_shapes() {
    // Every shape below is taken from real production code. A resolver that
    // cannot follow one of them is what produced five wrong answers.
    let literal = r#"metrics::counter!("tv_x_dropped_total").increment(0);"#;
    assert!(
        is_seeded_in(literal, &[String::from("\"tv_x_dropped_total\"")]),
        "shape 1 (inline literal) must resolve"
    );

    let via_const = "metrics::counter!(DROP_METRIC, \"feed\" => f).increment(0);";
    assert!(
        is_seeded_in(via_const, &[String::from("DROP_METRIC")]),
        "shape 2 (constant identifier) must resolve — attempt 1's blind spot"
    );

    let field = "\
        Self {\n\
            wal_dropped: metrics::counter!(WAL_DROP_METRIC, \"endpoint\" => e),\n\
        }\n\
        fn pre_register(&self) {\n\
            self.wal_dropped.increment(0);\n\
        }";
    assert!(
        is_seeded_in(field, &[String::from("WAL_DROP_METRIC")]),
        "shape 3 (struct field seeded elsewhere) must resolve — attempt 3's blind spot"
    );

    let array = "\
        let ticks_lost_channel_full = WS_TYPES_BY_INDEX.map(|t| {\n\
            metrics::counter!(\"tv_ticks_lost_total\", \"ws_type\" => t)\n\
        });\n\
        for idx in 0..N {\n\
            counters.ticks_lost_channel_full[idx].increment(0);\n\
        }";
    assert!(
        is_seeded_in(array, &[String::from("\"tv_ticks_lost_total\"")]),
        "shape 4 (array of handles seeded in a loop) must resolve — attempt 4's blind spot"
    );

    // And the negative: a lone increment is NOT a seed. Without this the
    // whole test passes on any file that mentions the counter at all.
    let unseeded = r#"metrics::counter!("tv_y_dropped_total").increment(1);"#;
    assert!(
        !is_seeded_in(unseeded, &[String::from("\"tv_y_dropped_total\"")]),
        "an increment(1) must NEVER be mistaken for a seed"
    );

    // A seed on a DIFFERENT counter later in the file must not satisfy this
    // one — the statement bound is what stops that.
    let neighbour = "\
        metrics::counter!(\"tv_z_dropped_total\").increment(1);\n\
        metrics::counter!(\"tv_other_total\").increment(0);";
    assert!(
        !is_seeded_in(neighbour, &[String::from("\"tv_z_dropped_total\"")]),
        "a neighbouring counter's seed must not satisfy an unseeded one"
    );
}

/// Shape 5 — the metric name reaches the macro through a PARAMETER.
///
/// Taken from real production code: `OutOfWindowCounters::new` is handed a
/// name const and seeds every handle it builds, so the metric name appears at
/// no `counter!` site anywhere and shapes 1-4 are structurally blind to it.
/// The resolver reported a genuinely-seeded counter as UNSEEDED on its first
/// run against this shape, which is the false-finding class this repository
/// keeps paying for.
#[test]
fn the_resolver_follows_the_generic_constructor_shape() {
    // The const, the call that hands it over, and the constructor that seeds.
    //
    // Every closing brace in this fixture is INDENTED deliberately, and it is
    // load-bearing rather than cosmetic. `assertion_free_test_ratchet` extracts
    // a test body up to the first line that is EXACTLY the fn's closing brace
    // at column 0, so a bare `}` inside this raw string truncates the body
    // before the asserts below and reports this test as proving nothing. It did
    // exactly that when first written, and CI caught it. Keep them indented.
    let seeding = r#"
pub const TV_X_OUT_OF_WINDOW: &str = "tv_x_out_of_window_refused_total";
fn build(feed: Feed) -> OutOfWindowCounters {
    OutOfWindowCounters::new(feed, TV_X_OUT_OF_WINDOW, REASONS)
    }
    pub(crate) fn new(feed: Feed, counter: &'static str) -> Self {
        let make = |reason: &'static str| {
            let c = metrics::counter!(counter, "reason" => reason);
            c.increment(0);
            c
        };
        Self { handles: [make("a")] }
    }
"#;
    let tokens = [
        String::from("\"tv_x_out_of_window_refused_total\""),
        String::from("TV_X_OUT_OF_WINDOW"),
    ];
    assert!(
        is_seeded_via_generic_ctor(seeding, &tokens),
        "shape 5 must be followed: the name is passed to a constructor that \
         seeds every handle it builds"
    );

    // The negative half, and it is the half that matters. Same call shape,
    // but the constructor never seeds — so the counter really is unseeded and
    // the resolver must NOT be satisfied merely because a constructor exists.
    let not_seeding = seeding.replace("            c.increment(0);\n", "");
    assert!(
        !is_seeded_via_generic_ctor(&not_seeding, &tokens),
        "a constructor that does not seed must not satisfy shape 5 — \
         otherwise this shape is a rubber stamp for every counter in the file"
    );

    // A counter that is merely PRESENT in a file containing a seeding
    // constructor must not pass: it was never handed to it.
    let bystander = [String::from("\"tv_unrelated_dropped_total\"")];
    assert!(
        !is_seeded_via_generic_ctor(seeding, &bystander),
        "shape 5 requires the token to be an ARGUMENT to the constructor, \
         not just a string living in the same file"
    );
}
