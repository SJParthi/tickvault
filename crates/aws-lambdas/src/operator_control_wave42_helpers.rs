//! Wave 42 bounded caching, Muhurat data-destructive lock, and CloudWatch
//! alarm pagination helpers extracted from `operator_control.rs` to keep the
//! root handler under `source_size_ratchet_guard`'s 10,000-line ceiling.

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use super::{SECRET_TTL_SECS, is_data_destructive_locked};

/// Maximum distinct SSM parameter names retained in `AwsShell::param_cache`.
pub(super) const MAX_PARAM_CACHE_ENTRIES: usize = 64;

/// Maximum CloudWatch `DescribeAlarms` pages followed per portal status read.
pub(super) const MAX_ALARM_PAGES: usize = 10;
pub(super) const ALARM_PAGE_MAX_RECORDS: i32 = 100;
pub(super) const ALARMS_TRUNCATED_SENTINEL: &str = "... (truncated: more firing alarms exist)";

/// True inside the regular daily data-destructive lock (09:00–15:52 IST) OR
/// on a listed Muhurat date / inside its active Muhurat box window (covering
/// evening Muhurat sessions and any post-midnight tail).
pub fn is_data_destructive_locked_with_muhurat(now_utc: DateTime<Utc>, muhurat_raw: &str) -> bool {
    is_data_destructive_locked(now_utc)
        || crate::muhurat_window::is_muhurat_date_raw(now_utc, muhurat_raw)
        || crate::muhurat_window::in_muhurat_up_window_raw(now_utc, muhurat_raw)
}

/// Store a non-empty SSM parameter value in `cache` while bounding the map at
/// [`MAX_PARAM_CACHE_ENTRIES`]. Empty error values are never cached (and remove
/// any stale entry for `param`).
pub(super) fn store_cached_param(
    cache: &mut HashMap<String, (String, std::time::Instant)>,
    param: &str,
    value: &str,
    now: std::time::Instant,
) {
    if value.is_empty() {
        cache.remove(param);
        return;
    }
    if !cache.contains_key(param) && cache.len() >= MAX_PARAM_CACHE_ENTRIES {
        cache.retain(|_, (_, ts)| {
            now.saturating_duration_since(*ts).as_secs_f64() <= SECRET_TTL_SECS
        });
        if cache.len() >= MAX_PARAM_CACHE_ENTRIES
            && let Some(oldest_key) = cache
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
    }
    cache.insert(param.to_string(), (value.to_string(), now));
}

pub(super) async fn paginate_firing_alarms<F, Fut>(mut fetch_page: F) -> Option<(Vec<String>, bool)>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<(Vec<String>, Option<String>), String>>,
{
    let mut names = Vec::new();
    let mut next_token: Option<String> = None;
    for _ in 0..MAX_ALARM_PAGES {
        let (page_names, page_next) = match fetch_page(next_token).await {
            Ok(page) => page,
            Err(exc) => {
                tracing::warn!(exc = %exc, "operator-portal describe_alarms failed");
                return None;
            }
        };
        names.extend(page_names);
        next_token = page_next.filter(|t| !t.is_empty());
        if next_token.is_none() {
            break;
        }
    }
    Some((names, next_token.is_some()))
}

pub(super) async fn firing_alarms_from_client(
    cw: &aws_sdk_cloudwatch::Client,
) -> Option<(Vec<String>, bool)> {
    let res = paginate_firing_alarms(|token| async move {
        let mut req = cw
            .describe_alarms()
            .state_value(aws_sdk_cloudwatch::types::StateValue::Alarm)
            .alarm_types(aws_sdk_cloudwatch::types::AlarmType::MetricAlarm)
            .alarm_types(aws_sdk_cloudwatch::types::AlarmType::CompositeAlarm)
            .max_records(ALARM_PAGE_MAX_RECORDS);
        if let Some(tok) = token {
            req = req.next_token(tok);
        }
        let out = req
            .send()
            .await
            .map_err(|exc| crate::clients::aws_error_text(&exc))?;
        let mut page_names: Vec<String> = out
            .metric_alarms()
            .iter()
            .filter_map(|a| a.alarm_name().map(ToString::to_string))
            .collect();
        page_names.extend(
            out.composite_alarms()
                .iter()
                .filter_map(|a| a.alarm_name().map(ToString::to_string)),
        );
        let next = out.next_token().map(ToString::to_string);
        Ok((page_names, next))
    })
    .await;
    if let Some((ref names, true)) = res {
        tracing::warn!(
            count = names.len(),
            max_pages = MAX_ALARM_PAGES,
            "operator-portal describe_alarms truncated at page cap"
        );
    }
    res
}
