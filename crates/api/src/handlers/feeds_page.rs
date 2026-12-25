//! Feed status webpage, served at `GET /feeds`.
//!
//! One self-contained HTML page (no framework, no build step, no external
//! CDN) that shows each feed's state and health:
//! - `GET /api/feeds`        → each feed's on/off state
//! - `GET /api/feeds/health` → each feed's health verdict
//!
//! It offers NO switch (2026-12-24). It drew an on/off slider per feed since
//! 2026-06-21, but no socket reads the flag behind it and
//! `POST /api/feeds/{feed}` answers 409 for every feed, so each click was
//! refused. A feed changes by configuration and a restart. The API-token box
//! went with the slider: both reads are public.
//!
//! The feed rows are rendered from [`Feed::ALL`], so a future feed needs no
//! edit here.

use axum::http::header;
use axum::response::{Html, IntoResponse};
use serde::Serialize;
use tickvault_common::feed::Feed;

/// Content-Security-Policy for the page (security-review LOW/MEDIUM): same-origin
/// only, inline script/style allowed (the page is one self-contained file with no
/// CDN), and `frame-ancestors 'self'` blocks click-jacking via a hostile iframe.
const FEEDS_PAGE_CSP: &str = "default-src 'self'; script-src 'unsafe-inline'; \
     style-src 'unsafe-inline'; img-src 'self'; connect-src 'self'; \
     frame-ancestors 'self'; base-uri 'none'; form-action 'none'";

/// The self-contained feed status page (HTML + CSS + JS, no external
/// deps). Static content — served at `GET /feeds`.
const FEEDS_PAGE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>TickVault — Feed Status</title>
<style>
  :root { color-scheme: light dark; }
  body { font-family: system-ui, -apple-system, Segoe UI, Roboto, sans-serif;
         margin: 0; padding: 24px; max-width: 720px; margin-inline: auto;
         line-height: 1.5; }
  h1 { font-size: 1.4rem; margin: 0 0 4px; }
  .sub { color: #888; margin: 0 0 20px; font-size: 0.9rem; }
  .feed { display: flex; align-items: center; justify-content: space-between;
          padding: 16px; border: 1px solid #8884; border-radius: 12px;
          margin-bottom: 12px; }
  .feed .name { font-weight: 600; font-size: 1.1rem; }
  .feed .meta { color: #888; font-size: 0.85rem; margin-top: 2px; }
  .pill { font-size: 0.75rem; font-weight: 700; padding: 2px 8px;
          border-radius: 999px; margin-left: 8px; }
  .pill.on  { background: #15803d22; color: #15803d; }
  .pill.off { background: #99999922; color: #777; }
  /* Live-feed health verdict badge (SP6) — one colour per truthful verdict. */
  .badge { font-size: 0.7rem; font-weight: 800; letter-spacing: .03em;
           padding: 3px 9px; border-radius: 999px; margin-top: 6px;
           display: inline-block; }
  .badge.v-ok       { background: #15803d22; color: #15803d; } /* green  */
  .badge.v-degraded { background: #b4530922; color: #b45309; } /* amber  */
  .badge.v-down     { background: #b91c1c22; color: #b91c1c; } /* red    */
  .badge.v-disabled { background: #99999922; color: #777;    } /* grey   */
  .badge.v-unknown  { background: #6d28d922; color: #6d28d9; } /* purple */
  .badge.v-none     { background: #8881;     color: #999;    } /* neutral */
  #status { margin-top: 16px; font-size: 0.9rem; min-height: 1.2em; }
  .warn { color: #b45309; }
  .err  { color: #b91c1c; }
  .ok   { color: #15803d; }
</style>
</head>
<body>
  <h1>TickVault — Feed Status</h1>
  <p class="sub"><b>📊 Market data comes from two places: the live Dhan
     price feed, and the per-minute Dhan catch-up pulls.</b> Today's numbers
     are on the <a href="/board">Live Board</a>.</p>
  <p class="sub">This page only shows the feeds. It does <b>not</b> start or stop the live
     price feed: that is set in the settings file, and a change needs a restart.</p>

  <div id="feeds"></div>
  <div id="status"></div>

<script>
// Feed descriptors — SERVER-RENDERED from common::feed::Feed::ALL (the single
// source). Adding a feed to the enum makes its row appear here with ZERO page
// edits (operator: "no static, always dynamic"). JSON-injected (serde) so values
// are escape-safe; the DOM render below still uses textContent (XSS-proof).
const FEEDS = __TV_FEEDS_JSON__;

const feedsEl  = document.getElementById("feeds");
const statusEl = document.getElementById("status");

function setStatus(msg, cls) {
  statusEl.textContent = msg;
  statusEl.className = cls || "";
}

// SP6: verdict → badge label + CSS class. Unknown server values fall back to a
// neutral badge (never a wrong colour, never a crash).
const VERDICTS = {
  ok:       { label: "LIVE",     cls: "v-ok"       },
  degraded: { label: "DEGRADED", cls: "v-degraded" },
  down:     { label: "DOWN",     cls: "v-down"     },
  disabled: { label: "OFF",      cls: "v-disabled" },
  unknown:  { label: "UNKNOWN",  cls: "v-unknown"  },
};

// One refresh at a time. Every read ends after 10 s, so a dead line cannot
// hold the flag and leave old lights on screen.
const opts = () => ({ signal: AbortSignal.timeout(10000) });
let refreshing = false;
async function refresh() {
  if (refreshing) return;
  refreshing = true;
  try {
    const res = await fetch("/api/feeds", opts());
    if (!res.ok) { feedsEl.replaceChildren(); setStatus("Failed to read feeds (HTTP " + res.status + ").", "err"); return; }
    const data = await res.json();
    // SP6: best-effort live-feed health overlay. If it fails, the on/off rows
    // still render (badge shows a neutral "—").
    const health = await fetchHealth();
    render(data, health);
    setStatus("Updated " + new Date().toLocaleTimeString(), "ok");
  } catch (e) {
    feedsEl.replaceChildren();
    setStatus("Network error reading feeds.", "err");
  } finally {
    refreshing = false;
  }
}

// SP6: fetch GET /api/feeds/health and index the rows by feed key. Best-effort:
// any error returns an empty map so the page degrades to the on/off rows.
async function fetchHealth() {
  try {
    const res = await fetch("/api/feeds/health", opts());
    if (!res.ok) return {};
    const body = await res.json();
    const byKey = {};
    for (const row of (body.feeds || [])) { byKey[row.feed] = row; }
    return byKey;
  } catch (e) {
    return {};
  }
}

function render(data, health) {
  // Build every node with createElement + textContent (never innerHTML) so no
  // value can ever be interpreted as markup — XSS-proof by construction even if a
  // future feed label/description comes from the server (security-review HIGH).
  health = health || {};
  feedsEl.replaceChildren();
  for (const f of FEEDS) {
    const enabled = !!data[f.key + "_enabled"];
    // Generic per-feed lane-stalled honesty (dynamic — no hardcoded feed name):
    // enabled in the API but the lane was not spawned at boot.
    const laneStalled = (enabled && data[f.key + "_lane_running"] === false);
    const row = document.createElement("div");
    row.className = "feed";

    const left = document.createElement("div");
    const nameDiv = document.createElement("div");
    nameDiv.className = "name";
    nameDiv.textContent = f.label;
    const pill = document.createElement("span");
    pill.className = "pill " + (enabled ? "on" : "off");
    pill.textContent = enabled ? "ON" : "OFF";
    nameDiv.appendChild(pill);

    const metaDiv = document.createElement("div");
    metaDiv.className = "meta" + (laneStalled ? " warn" : "");
    // Every feed starts from configuration, so a stalled lane has exactly one
    // honest explanation.
    metaDiv.textContent = laneStalled
      ? "Enabled, but the feed was not started at boot — set it on in config and restart to actually stream."
      : f.note;

    left.appendChild(nameDiv);
    left.appendChild(metaDiv);

    // SP6: live-feed health verdict badge + a compact, truthful health line.
    // The verdict comes straight from GET /api/feeds/health (registry-backed),
    // so the badge is never a false green — DOWN on disconnect/silence,
    // DEGRADED on dropped ticks, UNKNOWN if a feed's signals aren't wired.
    const hv = health[f.key];
    const badge = document.createElement("div");
    const vmap = (hv && VERDICTS[hv.verdict]) ? VERDICTS[hv.verdict] : null;
    badge.className = "badge " + (vmap ? vmap.cls : "v-none");
    // Honesty (hostile-review LOW): a neutral "—" means we could NOT read the
    // health — never imply "fine". Tooltip disambiguates the grey badge.
    if (!vmap) badge.title = "health unavailable — could not read /api/feeds/health";
    badge.textContent = vmap ? vmap.label : "—";
    left.appendChild(badge);

    if (hv) {
      const healthLine = document.createElement("div");
      healthLine.className = "meta";
      // Plain-English, no jargon (operator commandments). Numbers are real.
      const parts = [];
      if (hv.reason) parts.push(hv.reason);
      // Operator 2026-06-29: a feed that is subscribed and has not sent a
      // price yet is awaiting its first tick, not "not connected". Once it has
      // sent one, no live connection means just that.
      const subscribed = (hv.subscribed_total || 0) > 0;
      if (hv.connected) {
        parts.push("connected");
      } else if (subscribed) {
        parts.push(hv.last_tick_age_secs == null ? "awaiting first tick" : "not connected");
      } else {
        parts.push("not connected");
      }
      // Connect+subscribe PROOF (2026-06-28): how many SIDs the feed subscribed today.
      if (subscribed) parts.push("subscribed " + hv.subscribed_total);
      // Honest-feed PROOF (2026-06-29): records the producer DECODED+EMITTED vs
      // DECODED-but-DROPPED (e.g. an unmapped instrument) — makes "streaming but 0
      // ticks" show its cause. "unmatched" is the plain word for a sid-map miss.
      if ((hv.decoded_emitted || 0) > 0) parts.push("decoded " + hv.decoded_emitted);
      if ((hv.decoded_dropped || 0) > 0) parts.push(hv.decoded_dropped + " unmatched");
      if (hv.last_tick_age_secs === null || hv.last_tick_age_secs === undefined) {
        parts.push("no tick yet");
      } else {
        parts.push("last tick " + hv.last_tick_age_secs + "s ago");
      }
      parts.push((hv.ticks_total || 0) + " ticks");
      if ((hv.drops_total || 0) > 0) parts.push(hv.drops_total + " dropped");
      healthLine.textContent = parts.join(" · ");
      left.appendChild(healthLine);
    }

    row.appendChild(left);
    feedsEl.appendChild(row);
  }
}

refresh();
// SP6: auto-refresh every 5s so the health lights update live ("watch in real
// time"). Skip polling when the tab is hidden (security-review LOW — no needless
// load on a backgrounded tab).
setInterval(() => { if (!document.hidden) refresh(); }, 5000);
</script>
</body>
</html>
"#;

/// Placeholder in [`FEEDS_PAGE_HTML`] replaced at render time with the JSON feed
/// descriptor array built from [`Feed::ALL`].
const FEEDS_JSON_MARKER: &str = "__TV_FEEDS_JSON__";

/// One feed's row descriptor for the page's JS — serialised to JSON and injected.
/// Built entirely from [`Feed::ALL`] so a future feed needs no page edit.
#[derive(Serialize)]
struct FeedRowDescriptor {
    key: &'static str,
    label: &'static str,
    note: String,
}

/// Build the per-feed UI note generically (no per-feed hardcoded copy) so any
/// future feed gets an accurate description automatically.
fn feed_note(feed: Feed) -> String {
    // Operator-scare fix (2026-07-20): a retired live-WS lane must never read
    // as a fault — OFF is the designed runtime; the per-minute REST cadence
    // pulls are the market-data capture for such a lane.
    //
    // UNREACHABLE as of 2026-08-22 and deliberately kept: `live_ws_retired()`
    // returns false for every feed since the Dhan lane was revived
    // (2026-08-09/11 operator quotes). Keeping the branch means a future
    // retirement is one predicate arm away with no page edit; deleting it
    // would put this copy back in a hardcoded per-feed `if`, which is what
    // the generic `feed_note` exists to avoid.
    if feed.live_ws_retired() {
        return format!(
            "{} live-WS lane (retired) — off by design. Market data arrives \
             via the per-minute REST cadence pulls instead.",
            feed.display_name()
        );
    }
    format!(
        "{} live price feed. Shown here, not switched here: a change needs the settings file \
         and a restart.",
        feed.display_name()
    )
}

/// The JSON descriptor array for every feed in [`Feed::ALL`]. `serde_json` escapes
/// all values, so injecting it into the page script is safe by construction.
fn feeds_descriptors_json() -> String {
    let rows: Vec<FeedRowDescriptor> = Feed::ALL
        .iter()
        .copied()
        .map(|feed| FeedRowDescriptor {
            key: feed.as_str(),
            label: feed.display_name(),
            note: feed_note(feed),
        })
        .collect();
    // Infallible for this fixed struct; fall back to an empty array rather than panic.
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
}

/// Render the full feed status page with the `Feed::ALL`-derived descriptor array
/// injected (operator: "no static, always dynamic").
fn render_feeds_page_html() -> String {
    FEEDS_PAGE_HTML.replace(FEEDS_JSON_MARKER, &feeds_descriptors_json())
}

/// `GET /feeds` — serve the feed status webpage. Public route (the HTML shell
/// holds no secrets, and both endpoints it reads are public). Ships `X-Frame-Options: SAMEORIGIN` + a CSP with
/// `frame-ancestors 'self'` to block click-jacking (security-review). The feed rows
/// are rendered dynamically from [`Feed::ALL`].
// WIRING-EXEMPT: wired at crates/api/src/lib.rs as `get(handlers::feeds_page::feeds_page)`. An axum route handler is passed by REFERENCE and never called by us, so the guard's `name(` call-shape matcher cannot see it — true of every page handler here, not a dormancy claim.
pub async fn feeds_page() -> impl IntoResponse {
    (
        [
            (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
            (header::CONTENT_SECURITY_POLICY, FEEDS_PAGE_CSP),
        ],
        Html(render_feeds_page_html()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_feeds_page_is_an_html_document() {
        assert!(
            FEEDS_PAGE_HTML.starts_with("<!DOCTYPE html>"),
            "is an HTML document"
        );
        assert!(
            FEEDS_PAGE_HTML.contains("TickVault — Feed Status"),
            "has the title"
        );
        // Operator-scare fix (2026-07-20): the REST cadence capture status is
        // RE-POINTED 2026-08-26. These two pinned "per-minute REST cadence"
        // and "RETIRED live-WS lanes". The second was the harmful one: the
        // Dhan live lane was revived 2026-08-09 and runs, so the page told the
        // operator that the switch beside his RUNNING feed was retired and
        // safe to ignore — and this assertion is what kept that sentence
        // there. The page must say the live feed exists and that this page
        // does not control it.
        assert!(
            FEEDS_PAGE_HTML.contains("live Dhan") && FEEDS_PAGE_HTML.contains("catch-up pulls"),
            "the page must name BOTH market-data sources"
        );
        assert!(
            FEEDS_PAGE_HTML.contains("does <b>not</b> start or stop the live"),
            "the page must say plainly that it does not control the live feed"
        );
        assert!(
            !FEEDS_PAGE_HTML.contains("RETIRED live-WS lanes"),
            "the live-WS lane is not retired — it was revived 2026-08-09"
        );
    }

    #[test]
    fn test_feeds_page_uses_no_innerhtml_for_rendered_data() {
        // XSS-proofing (security-review HIGH): the per-feed render path builds DOM
        // nodes with textContent — no `innerHTML` assignment of rendered values.
        assert!(
            FEEDS_PAGE_HTML.contains("textContent"),
            "renders via textContent"
        );
        assert!(
            !FEEDS_PAGE_HTML.contains("left.innerHTML"),
            "no innerHTML injection of feed data"
        );
    }

    #[test]
    fn test_feeds_page_csp_blocks_clickjacking() {
        assert!(
            FEEDS_PAGE_CSP.contains("frame-ancestors 'self'"),
            "CSP blocks hostile iframe embedding"
        );
    }

    /// Regression (2026-12-24): a read on a dead line never ended, so old
    /// green lights stayed on screen.
    #[test]
    fn test_regression_feeds_page_bounds_every_read_and_drops_old_lights() {
        assert!(FEEDS_PAGE_HTML.contains("signal: AbortSignal.timeout(10000)"));
        assert_eq!(FEEDS_PAGE_HTML.matches("fetch(").count(), 2);
        assert_eq!(FEEDS_PAGE_HTML.matches(", opts());").count(), 2);
        for failed in [
            "if (!res.ok) { feedsEl.replaceChildren();",
            "feedsEl.replaceChildren();\n    setStatus(\"Network error reading feeds.\"",
        ] {
            assert!(FEEDS_PAGE_HTML.contains(failed), "{failed}");
        }
        // A feed that lost its connection after sending prices says so, with
        // its subscribe count beside it.
        assert!(FEEDS_PAGE_HTML.contains(
            "hv.last_tick_age_secs == null ? \"awaiting first tick\" : \"not connected\""
        ));
    }

    #[test]
    fn test_feeds_page_offers_no_switch_the_server_refuses() {
        // `POST /api/feeds/{feed}` answers 409 for every feed (pinned beside
        // it in `feeds.rs`), so the page reads and never writes.
        let html = render_feeds_page_html();
        assert!(html.contains("fetch(\"/api/feeds\", "), "reads the state");
        for gone in [
            "method:",
            "\"POST\"",
            "checkbox",
            "<input",
            "<button",
            "setFeed",
            "toggleable",
            "turn on/off",
            "Authorization",
            "tv_api_token",
        ] {
            assert!(!html.contains(gone), "the page still carries `{gone}`");
        }
        assert!(html.contains("a change needs the settings file and a restart"));
    }

    #[test]
    fn test_feeds_page_renders_both_feeds() {
        let html = render_feeds_page_html();
        for key in ["\"key\":\"dhan\"", "\"key\":\"truedata\""] {
            assert!(html.contains(key), "{key} row present (rendered)");
        }
    }

    #[test]
    fn test_feeds_page_has_a_row_for_every_feed_in_feed_all() {
        // Anti-regression guard (the NTM 2-role→3-role lesson): the page is now
        // SERVER-RENDERED from `Feed::ALL`, so structurally it cannot miss a feed —
        // this test proves every feed key appears in the rendered descriptor JSON.
        // Add a feed to the enum → its row appears here automatically (zero page
        // edits), and this test keeps it honest.
        let html = render_feeds_page_html();
        for &feed in Feed::ALL {
            let needle = format!("\"key\":\"{}\"", feed.as_str());
            assert!(
                html.contains(&needle),
                "rendered feed status page is missing a row for feed '{}' (Feed::ALL)",
                feed.as_str()
            );
            // The label + a non-empty note are present too.
            assert!(
                html.contains(feed.display_name()),
                "rendered page missing display label for '{}'",
                feed.as_str()
            );
        }
    }

    #[test]
    fn test_feeds_page_is_fully_dynamic_no_static_feed_rows() {
        // Operator: "no static, always dynamic". The template carries the marker,
        // NOT a hardcoded feed array; the rows only exist after rendering from
        // Feed::ALL.
        assert!(
            FEEDS_PAGE_HTML.contains(FEEDS_JSON_MARKER),
            "template must hold the injection marker, not static rows"
        );
        assert!(
            !FEEDS_PAGE_HTML.contains("\"key\":\"dhan\""),
            "template must NOT contain a hardcoded feed row"
        );
    }

    #[test]
    fn test_feeds_page_fetches_health_endpoint() {
        // SP6: the page must read GET /api/feeds/health to render the verdict
        // badges. Guards against the page drifting from the health API.
        assert!(
            FEEDS_PAGE_HTML.contains("/api/feeds/health"),
            "page fetches the live-feed health endpoint"
        );
    }

    #[test]
    fn test_feeds_page_renders_verdict_badge() {
        // SP6: a verdict badge element is built (via createElement + textContent,
        // never innerHTML) and the verdict lookup table is present.
        assert!(
            FEEDS_PAGE_HTML.contains("class=\"badge ") || FEEDS_PAGE_HTML.contains("\"badge \""),
            "renders a verdict badge element"
        );
        assert!(
            FEEDS_PAGE_HTML.contains("const VERDICTS"),
            "has the verdict → label/colour lookup"
        );
        // The badge text/colour come from textContent + className, not innerHTML.
        assert!(
            FEEDS_PAGE_HTML.contains("badge.textContent"),
            "badge label set via textContent (XSS-proof)"
        );
    }

    #[test]
    fn test_feeds_page_has_all_five_verdict_colours() {
        // SP6: every truthful verdict has a distinct colour class so the operator
        // can tell OK / DEGRADED / DOWN / DISABLED / UNKNOWN apart at a glance.
        for cls in ["v-ok", "v-degraded", "v-down", "v-disabled", "v-unknown"] {
            assert!(
                FEEDS_PAGE_HTML.contains(cls),
                "verdict colour class '{cls}' present"
            );
        }
    }

    #[test]
    fn test_feeds_page_renders_subscribed_count() {
        // Connect+subscribe PROOF (2026-06-28): the page health line shows how many
        // SIDs the feed actually subscribed today ("subscribed 767").
        assert!(
            FEEDS_PAGE_HTML.contains("subscribed_total")
                && FEEDS_PAGE_HTML.contains("\"subscribed \""),
            "page must render the subscribe count from the health row"
        );
    }

    #[test]
    fn test_feeds_page_subscribed_implies_connected_when_not_streaming() {
        // Operator 2026-06-29: a subscribed-but-not-yet-streaming feed (e.g.
        // market closed) must NOT show a self-contradictory "not connected ·
        // subscribed 767". A successful subscribe proves the socket was up, so the
        // page derives "awaiting first tick" from the first-tick age beside them
        // rather than blurting "not connected" next to a subscribe count.
        assert!(
            FEEDS_PAGE_HTML.contains("awaiting first tick"),
            "page must render 'awaiting first tick' for a subscribed-but-not-streaming feed"
        );
        // The derivation reads BOTH the existing connected + subscribed_total
        // fields (no new API field) — guards the branch against drifting back to
        // an unconditional 'not connected'.
        assert!(
            FEEDS_PAGE_HTML.contains("const subscribed = (hv.subscribed_total || 0) > 0"),
            "connection wording must be derived from the subscribe proof"
        );
        assert!(
            FEEDS_PAGE_HTML.contains("} else if (subscribed) {"),
            "subscribed-but-not-connected branch present"
        );
    }

    #[test]
    fn test_feeds_page_renders_decode_counts() {
        // Honest-feed PROOF (2026-06-29): the page health line surfaces the
        // producer-side decoded+emitted ("decoded N") and decoded-but-dropped
        // ("N unmatched") counts so a sid-map mismatch ("streaming but 0 ticks")
        // is visible. Read from the health row's decoded_emitted / decoded_dropped.
        assert!(
            FEEDS_PAGE_HTML.contains("decoded_emitted") && FEEDS_PAGE_HTML.contains("\"decoded \""),
            "page must render the decoded+emitted count from the health row"
        );
        assert!(
            FEEDS_PAGE_HTML.contains("decoded_dropped")
                && FEEDS_PAGE_HTML.contains("\" unmatched\""),
            "page must render the decoded-but-dropped count from the health row"
        );
    }

    #[test]
    fn test_feeds_page_auto_refreshes() {
        // SP6: the lights must update live (operator: "watch in real time").
        assert!(
            FEEDS_PAGE_HTML.contains("setInterval(") && FEEDS_PAGE_HTML.contains("refresh()"),
            "page auto-refreshes the health on an interval"
        );
    }

    #[test]
    fn test_feeds_page_serialises_refresh_no_overlap() {
        // SP6 (hostile-review HIGH): two refreshes must not overlap on a slow
        // network. An in-flight guard serialises them.
        assert!(
            FEEDS_PAGE_HTML.contains("let refreshing = false")
                && FEEDS_PAGE_HTML.contains("if (refreshing) return"),
            "refresh() has an in-flight guard so concurrent refreshes can't race \
             replaceChildren()"
        );
    }

    #[test]
    fn test_feeds_page_surfaces_lane_not_running_honesty() {
        // The lane-stalled honesty signal is now GENERIC per feed (no hardcoded
        // feed name): `data[f.key + "_lane_running"] === false` covers every feed,
        // so it reads dhan_lane_running / groww_lane_running / future feed#3 alike.
        assert!(
            FEEDS_PAGE_HTML.contains("_lane_running"),
            "page surfaces the per-feed lane-not-running honesty signal"
        );
    }
}
