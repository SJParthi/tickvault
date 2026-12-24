//! Loads the newest approved version (and, for a dynamic strategy, the newest
//! usable parameter and universe snapshots) from a local copy of one strategy's
//! published folder, runs every check, and decides what is live.
//!
//! Folder layout (contract §3): `<root>/v<N>/` with `params/<date>/` inside it,
//! and `<root>/universe/<date>/`. Any refusal keeps the previous accepted
//! version and snapshots live, writes a `Refused` and a `KeptPrevious` audit
//! event, and sends one alert. Cold: runs once before the open.

// O(1) EXEMPT: begin — cold path: runs once before the market opens (or in the dry-run CLI), never per tick. The strategy crate behind `engine::StrategyEngine` carries the hot-path contract (R4–R6).
use std::path::{Path, PathBuf};

use super::audit::{AlertSink, AuditEvent, AuditKind};
use super::check_files::{parse_candles, parse_signals, parse_values};
use super::engine::StrategyEngine;
use super::manifest::{VerifiedFolder, verify_files, verify_folder};
use super::recipe::{
    CHECK_CANDLES, CHECK_SIGNALS, CHECK_VALUES, GATES_FILE, GatesFile, PARAMS_FILE, ParamSnapshot,
    RECIPE_FILE, Recipe, SanityLimits, UNIVERSE_FILE, UniverseSnapshot, parse_json, parse_recipe,
};
use super::replay::{ReplayReport, replay};
use super::select::{pick_version, usable_snapshot_dates};
use super::{InstrumentKey, Refusal, gates};

/// What is live for one strategy after a load.
#[derive(Debug, Clone, PartialEq)]
pub struct Accepted {
    pub strategy: String,
    pub version: u32,
    pub recipe: Recipe,
    pub params: Option<(String, ParamSnapshot)>,
    pub universe_date: Option<String>,
    pub instruments: Vec<InstrumentKey>,
    pub replayed: ReplayReport,
}

/// The inputs a load needs from the running process.
pub struct LoadContext<'a> {
    /// The brutex commit tickvault was built against (the Cargo `rev`).
    pub built_commit: &'a str,
    /// Trading day `YYYY-MM-DD`; snapshots dated after it are ignored.
    pub trading_day: &'a str,
    /// Wall time for audit lines, `YYYY-MM-DDTHH:MM:SS+05:30`.
    pub at_ist: &'a str,
    /// Whether tickvault knows an instrument today.
    pub is_known: &'a dyn Fn(InstrumentKey) -> bool,
}

#[derive(Debug)]
pub struct LoadOutcome {
    /// What is live now: the new version if it passed, else the previous one.
    pub live: Option<Accepted>,
    /// True when `live` is newly accepted (not the previous one kept).
    pub changed: bool,
    pub events: Vec<AuditEvent>,
}

pub fn load<E: StrategyEngine + ?Sized>(
    root: &Path,
    ctx: &LoadContext<'_>,
    engine: &mut E,
    previous: Option<&Accepted>,
    alerts: &mut dyn AlertSink,
) -> LoadOutcome {
    let strategy = root
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut events = Vec::new();
    let ev = |kind,
              version,
              params_date: Option<String>,
              universe_date: Option<String>,
              detail: String| AuditEvent {
        at_ist: ctx.at_ist.to_owned(),
        kind,
        strategy: strategy.clone(),
        version,
        params_date,
        universe_date,
        detail,
    };
    let mut engine_touched = false;
    match try_load(root, ctx, engine, previous, &strategy, &mut engine_touched) {
        Ok((acc, note)) => {
            let unchanged = previous == Some(&acc);
            events.push(ev(
                AuditKind::Loaded,
                Some(acc.version),
                acc.params.as_ref().map(|(d, _)| d.clone()),
                acc.universe_date.clone(),
                format!(
                    "{} bars, {} values, {} signals replayed bit for bit{note}",
                    acc.replayed.bars, acc.replayed.values_checked, acc.replayed.signals_checked
                ),
            ));
            LoadOutcome {
                live: Some(acc),
                changed: !unchanged,
                events,
            }
        }
        Err((version, what, refusal)) => {
            let reason = refusal.to_string();
            events.push(ev(
                AuditKind::Refused,
                version,
                None,
                None,
                format!("{what}: {reason}"),
            ));
            alerts.refused(&strategy, &what, &reason);
            if let Some(p) = previous {
                if engine_touched
                    && let Err(restore_err) = engine.configure(
                        &p.recipe,
                        p.params.as_ref().map(|(_, s)| s),
                        &p.instruments,
                    )
                {
                    engine.reset();
                    let restore_reason = restore_err.to_string();
                    events.push(ev(
                        AuditKind::Refused,
                        Some(p.version),
                        p.params.as_ref().map(|(d, _)| d.clone()),
                        p.universe_date.clone(),
                        format!("restore previous engine failed: {restore_reason}"),
                    ));
                    alerts.refused(&strategy, "restore previous engine", &restore_reason);
                    return LoadOutcome {
                        live: None,
                        changed: false,
                        events,
                    };
                }
                events.push(ev(
                    AuditKind::KeptPrevious,
                    Some(p.version),
                    p.params.as_ref().map(|(d, _)| d.clone()),
                    p.universe_date.clone(),
                    "previous version and snapshots stay live".to_owned(),
                ));
            } else if engine_touched {
                engine.reset();
            }
            LoadOutcome {
                live: previous.cloned(),
                changed: false,
                events,
            }
        }
    }
}

type Failure = (Option<u32>, String, Refusal);

fn subdirs(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                out.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

struct CheckSet {
    candles: Vec<super::check_files::CheckBar>,
    values: super::check_files::CheckValues,
    signals: Vec<super::check_files::SignalRow>,
}

fn check_set(f: &VerifiedFolder) -> Result<CheckSet, Refusal> {
    Ok(CheckSet {
        candles: parse_candles(CHECK_CANDLES, f.file(CHECK_CANDLES)?)?,
        values: parse_values(CHECK_VALUES, f.file(CHECK_VALUES)?)?,
        signals: parse_signals(CHECK_SIGNALS, f.file(CHECK_SIGNALS)?)?,
    })
}

fn run_replay<E: StrategyEngine + ?Sized>(
    engine: &mut E,
    recipe: &Recipe,
    params: Option<&ParamSnapshot>,
    set: &CheckSet,
) -> Result<ReplayReport, Refusal> {
    // The check files name the instruments they cover; configure for exactly those.
    let mut keys: Vec<InstrumentKey> = set.candles.iter().map(|b| b.key).collect();
    keys.sort_unstable();
    keys.dedup();
    engine.configure(recipe, params, &keys)?;
    if let Some(rules) = recipe.session.as_ref() {
        // The strategy hears candle ends live, so it hears them here too.
        return super::candle_end_replay::replay_with_candle_ends(
            engine,
            &recipe.timeframes,
            rules.plan()?,
            (&set.candles, &set.values, &set.signals),
        );
    }
    replay(
        engine,
        &recipe.timeframes,
        &set.candles,
        &set.values,
        &set.signals,
    )
}

fn older_snapshot(dir: &Path) -> Result<(ParamSnapshot, GatesFile), Refusal> {
    let f = verify_files(dir, &[PARAMS_FILE, GATES_FILE])?;
    Ok((
        parse_json(f.file(PARAMS_FILE)?, PARAMS_FILE)?,
        parse_json(f.file(GATES_FILE)?, GATES_FILE)?,
    ))
}

/// What a new parameter snapshot is compared with when nothing is remembered
/// (a restart). Walks the `older` dates (newest first) from the oldest up and
/// keeps the newest that passes its Winner Gate and the sanity limits against
/// the one kept before it, so a snapshot refused earlier never becomes the
/// yardstick (audit 2026-12-24: 1.0 live, 4.0 refused, restart, 4.2 passed).
/// With none kept it is the newest older one, as before. O(older), cold.
///
/// Honest limit: a snapshot refused only for its check files (missing, damaged
/// or a replay that differed) looks accepted here; they are not read again.
///
/// # Errors
/// The newest older snapshot cannot be read: the load fails closed, as before.
/// An unreadable folder older than that is passed over.
fn sanity_baseline(
    pdir: &Path,
    older: &[String],
    limits: SanityLimits,
) -> Result<Option<ParamSnapshot>, Refusal> {
    let mut kept: Option<ParamSnapshot> = None;
    let mut newest: Option<ParamSnapshot> = None;
    for (age, date) in older.iter().enumerate().rev() {
        match older_snapshot(&pdir.join(date)) {
            Ok((snap, gate)) => {
                let passes = snap.date == *date
                    && gates::winner_gate(&gate).is_ok()
                    && gates::sanity(&snap, kept.as_ref(), limits).is_ok();
                if passes {
                    kept = Some(snap);
                } else if age == 0 {
                    newest = Some(snap);
                }
            }
            Err(r) if age == 0 => return Err(r),
            Err(_) => {}
        }
    }
    Ok(kept.or(newest))
}

fn try_load<E: StrategyEngine + ?Sized>(
    root: &Path,
    ctx: &LoadContext<'_>,
    engine: &mut E,
    previous: Option<&Accepted>,
    strategy: &str,
    engine_touched: &mut bool,
) -> Result<(Accepted, String), Failure> {
    let pick = pick_version(subdirs(root).iter().map(String::as_str));
    let Some(version) = pick.newest else {
        return Err((None, "version".to_owned(), Refusal::NoVersion));
    };
    let vdir: PathBuf = root.join(format!("v{version}"));
    let at_version = |what: &str, r: Refusal| (Some(version), what.to_owned(), r);

    let vfolder = verify_folder(&vdir).map_err(|r| at_version("version folder", r))?;
    let recipe = parse_recipe(
        vfolder
            .file(RECIPE_FILE)
            .map_err(|r| at_version("recipe", r))?,
        version,
        ctx.built_commit,
    )
    .map_err(|r| at_version("recipe", r))?;
    if recipe.name != strategy {
        return Err(at_version(
            "recipe",
            Refusal::BadRecipe(format!(
                "name {:?} does not match its folder {strategy:?}",
                recipe.name
            )),
        ));
    }
    let vchecks = check_set(&vfolder).map_err(|r| at_version("version check files", r))?;

    let mut note = String::new();
    if pick.missing_count > 0 {
        if usize::try_from(pick.missing_count).ok() == Some(pick.gaps.len()) {
            note.push_str(&format!("; version gap: {:?} not published", pick.gaps));
        } else {
            note.push_str(&format!(
                "; version gap: {} versions not published (ranges: {:?})",
                pick.missing_count, pick.gap_ranges
            ));
        }
    }
    if !pick.malformed.is_empty() {
        note.push_str(&format!("; ignored malformed folders {:?}", pick.malformed));
    }

    // Validate ALL universe, parameter, winner-gate, sanity-gate, and static
    // instrument checks BEFORE touching `engine` with any replay.
    let (params, universe_date, instruments, param_checks) = if recipe.dynamic {
        // UNIVERSE snapshot.
        let udir = root.join("universe");
        let (udates, ubad) =
            usable_snapshot_dates(subdirs(&udir).iter().map(String::as_str), ctx.trading_day);
        let Some(udate) = udates.first().cloned() else {
            return Err(at_version(
                "universe snapshot",
                Refusal::Gate("no universe snapshot on or before the trading day".to_owned()),
            ));
        };
        if !ubad.is_empty() {
            note.push_str(&format!("; ignored malformed universe folders {ubad:?}"));
        }
        let ufolder =
            verify_folder(&udir.join(&udate)).map_err(|r| at_version("universe snapshot", r))?;
        let usnap: UniverseSnapshot = parse_json(
            ufolder
                .file(UNIVERSE_FILE)
                .map_err(|r| at_version("universe snapshot", r))?,
            UNIVERSE_FILE,
        )
        .map_err(|r| at_version("universe snapshot", r))?;
        if usnap.date != udate {
            return Err(at_version(
                "universe snapshot",
                Refusal::Gate(format!(
                    "universe.json date {} is in folder {udate}",
                    usnap.date
                )),
            ));
        }
        gates::universe(&usnap, ctx.is_known).map_err(|r| at_version("universe snapshot", r))?;

        // PARAMETER snapshot.
        let pdir = vdir.join("params");
        let (pdates, pbad) =
            usable_snapshot_dates(subdirs(&pdir).iter().map(String::as_str), ctx.trading_day);
        let Some(pdate) = pdates.first().cloned() else {
            return Err(at_version(
                "parameter snapshot",
                Refusal::Gate("no parameter snapshot on or before the trading day".to_owned()),
            ));
        };
        if !pbad.is_empty() {
            note.push_str(&format!("; ignored malformed params folders {pbad:?}"));
        }
        let pfolder =
            verify_folder(&pdir.join(&pdate)).map_err(|r| at_version("parameter snapshot", r))?;
        let psnap: ParamSnapshot = parse_json(
            pfolder
                .file(PARAMS_FILE)
                .map_err(|r| at_version("parameter snapshot", r))?,
            PARAMS_FILE,
        )
        .map_err(|r| at_version("parameter snapshot", r))?;
        if psnap.date != pdate {
            return Err(at_version(
                "parameter snapshot",
                Refusal::Gate(format!(
                    "params.json date {} is in folder {pdate}",
                    psnap.date
                )),
            ));
        }
        let gfile: GatesFile = parse_json(
            pfolder
                .file(GATES_FILE)
                .map_err(|r| at_version("parameter snapshot", r))?,
            GATES_FILE,
        )
        .map_err(|r| at_version("parameter snapshot", r))?;
        gates::winner_gate(&gfile).map_err(|r| at_version("parameter snapshot", r))?;
        // Sanity against the previous snapshot: the live one if it is this
        // version, else (after a restart) the newest older one of this version
        // that passes the gates itself.
        let prev_params: Option<ParamSnapshot> = match previous {
            Some(p) if p.version == version => p.params.as_ref().map(|(_, s)| s.clone()),
            _ => sanity_baseline(&pdir, &pdates[1..], recipe.sanity_limits)
                .map_err(|r| at_version("previous parameter snapshot", r))?,
        };
        gates::sanity(&psnap, prev_params.as_ref(), recipe.sanity_limits)
            .map_err(|r| at_version("parameter snapshot", r))?;
        let pchecks =
            check_set(&pfolder).map_err(|r| at_version("parameter snapshot check files", r))?;
        (
            Some((pdate, psnap)),
            Some(udate),
            usnap.instruments,
            Some(pchecks),
        )
    } else {
        for k in &recipe.instruments {
            if !(ctx.is_known)(*k) {
                return Err(at_version(
                    "recipe",
                    Refusal::Gate(format!(
                        "instrument {}/{} is not in today's instrument list",
                        k.security_id, k.exchange_segment
                    )),
                ));
            }
        }
        (None, None, recipe.instruments.clone(), None)
    };

    if let Some(prev) = previous
        && prev.strategy == strategy
        && prev.version == version
        && prev.recipe == recipe
        && prev.params == params
        && prev.universe_date == universe_date
        && prev.instruments == instruments
    {
        return Ok((prev.clone(), note));
    }

    // A strategy that names contracts by rule must bring strike answers, and
    // every one must match tickvault's own.
    let uses_rules = vchecks
        .signals
        .iter()
        .chain(param_checks.iter().flat_map(|c| c.signals.iter()))
        .any(|s| s.contract_rule.is_some());
    let strike_answers = super::strike_quiz::check_folder(&vfolder, uses_rules)
        .map_err(|r| at_version("strike answers", r))?;
    if strike_answers > 0 {
        note.push_str(&format!("; {strike_answers} strike answers matched"));
    }

    // Now replay the approved method (and parameter snapshot for dynamic).
    // Any failure from here on causes `load` to restore `engine` back to `previous`.
    *engine_touched = true;
    let mut replayed =
        run_replay(engine, &recipe, None, &vchecks).map_err(|r| at_version("version replay", r))?;
    if let (Some((_, psnap)), Some(pchecks)) = (params.as_ref(), param_checks.as_ref()) {
        let r2 = run_replay(engine, &recipe, Some(psnap), pchecks)
            .map_err(|r| at_version("parameter snapshot replay", r))?;
        replayed.bars += r2.bars;
        replayed.values_checked += r2.values_checked;
        replayed.signals_checked += r2.signals_checked;
    }

    // Configure for live with exactly what was checked.
    engine
        .configure(&recipe, params.as_ref().map(|(_, p)| p), &instruments)
        .map_err(|r| at_version("configure", r))?;
    Ok((
        Accepted {
            strategy: strategy.to_owned(),
            version,
            recipe,
            params,
            universe_date,
            instruments,
            replayed,
        },
        note,
    ))
}
// O(1) EXEMPT: end
