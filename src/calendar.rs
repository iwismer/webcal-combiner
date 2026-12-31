use crate::config::{redact_url, SourceCalendar};
use anyhow::{anyhow, Context, Result};
use moka::future::Cache;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::timeout;

#[derive(Clone)]
pub struct CalendarService {
    client: reqwest::Client,
    cache: Option<Arc<Cache<String, String>>>,
    config: Arc<crate::config::Config>,
}

impl CalendarService {
    pub fn new(enable_cache: bool, config: Arc<crate::config::Config>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.request_timeout_seconds))
            .build()
            .expect("Failed to create HTTP client");

        let cache = if enable_cache {
            Some(Arc::new(
                Cache::builder()
                    .time_to_live(Duration::from_secs(config.cache_ttl_seconds))
                    .build(),
            ))
        } else {
            None
        };

        Self {
            client,
            cache,
            config,
        }
    }

    async fn fetch_calendar(&self, url: &str) -> Result<String> {
        let safe_url = redact_url(url);

        // Check cache first
        if let Some(ref cache) = self.cache {
            if let Some(cached) = cache.get(url).await {
                tracing::debug!("Cache hit for URL: {}", safe_url);
                return Ok(cached);
            }
        }

        tracing::debug!("Fetching calendar from URL: {}", safe_url);

        let response = timeout(
            Duration::from_secs(self.config.request_timeout_seconds),
            self.client.get(url).send(),
        )
        .await
        .context("Request timed out")?
        .map_err(|e| e.without_url())
        .context(format!("Failed to send request to {}", safe_url))?;

        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("HTTP error: {} for URL: {}", status, safe_url);
        }

        let body = response
            .text()
            .await
            .map_err(|e| e.without_url())
            .context(format!("Failed to read response body from {}", safe_url))?;

        // Store in cache if enabled
        if let Some(ref cache) = self.cache {
            cache.insert(url.to_string(), body.clone()).await;
        }

        Ok(body)
    }

    pub async fn generate_combined_calendar(
        &self,
        name: &str,
        calendars: &[SourceCalendar],
    ) -> Result<String> {
        // Fetch all calendars in parallel, cancelling remaining tasks on the first failure.
        let mut tasks = JoinSet::new();
        for (idx, cal) in calendars.iter().enumerate() {
            let service = self.clone();
            let url = cal.url.clone();
            let cal_name = cal.name.clone();
            tasks.spawn(async move {
                let result = service
                    .fetch_calendar(&url)
                    .await
                    .context(format!("Failed to fetch calendar: {}", cal_name));
                (idx, result)
            });
        }

        let mut fetched: Vec<Option<String>> = vec![None; calendars.len()];
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok((idx, Ok(body))) => fetched[idx] = Some(body),
                Ok((_, Err(err))) => {
                    tasks.abort_all();
                    return Err(err);
                }
                Err(join_err) => {
                    tasks.abort_all();
                    return Err(anyhow!("Failed to join calendar fetch task: {}", join_err));
                }
            }
        }

        let mut fetched_calendars = Vec::with_capacity(calendars.len());
        for (cal, body) in calendars.iter().zip(fetched) {
            let body = body.ok_or_else(|| anyhow!("Missing fetched calendar for {}", cal.name))?;
            fetched_calendars.push((cal.name.clone(), body));
        }

        Ok(combine_fetched_calendars(name, &fetched_calendars))
    }

    pub async fn combine_all_calendars(&self, calendars: &[SourceCalendar]) -> Result<String> {
        self.generate_combined_calendar("all-calendars", calendars)
            .await
    }
}

/// Unfolds RFC 5545 folded lines and normalizes line endings to `\n`.
fn unfold_ics(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(normalized.len());
    let mut chars = normalized.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\n' {
            match chars.peek() {
                Some(' ') | Some('\t') => {
                    chars.next();
                }
                _ => out.push('\n'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Appends a single content line, folding at 75 octets without splitting UTF-8 characters.
fn push_folded_line(out: &mut String, line: &str) {
    let mut used = 0usize;
    for ch in line.chars() {
        let len = ch.len_utf8();
        if used + len > 75 {
            out.push_str("\r\n ");
            used = 1;
        }
        out.push(ch);
        used += len;
    }
    out.push_str("\r\n");
}

fn escape_ics_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            ';' => escaped.push_str("\\;"),
            ',' => escaped.push_str("\\,"),
            '\n' | '\r' => escaped.push_str("\\n"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Splits a content line at the first colon that is not inside a quoted parameter value.
fn split_content_line(line: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    for (idx, byte) in line.bytes().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b':' if !in_quotes => return Some((&line[..idx], &line[idx + 1..])),
            _ => {}
        }
    }
    None
}

fn extract_tzid<'a>(lines: &[&'a str]) -> Option<&'a str> {
    for line in lines {
        if let Some((raw_prop, value)) = split_content_line(line) {
            let prop_name = raw_prop.split(';').next().unwrap_or(raw_prop);
            if prop_name.eq_ignore_ascii_case("TZID") {
                let tzid = value.trim();
                if !tzid.is_empty() {
                    return Some(tzid);
                }
            }
        }
    }
    None
}

fn modify_event_block(block: &[&str], source_name: &str, source_idx: usize) -> Vec<String> {
    let escaped_source = escape_ics_text(source_name);
    let uid_namespace = format!("{}#{}", escaped_source, source_idx);
    let mut result = Vec::with_capacity(block.len());
    let mut depth = 0usize;

    for line in block {
        if let Some((raw_prop, value)) = split_content_line(line) {
            let prop_name = raw_prop.split(';').next().unwrap_or(raw_prop);
            if prop_name.eq_ignore_ascii_case("BEGIN") {
                depth += 1;
            } else if prop_name.eq_ignore_ascii_case("END") {
                depth = depth.saturating_sub(1);
            } else if depth == 1 {
                // Only rewrite properties directly inside the VEVENT, not inside nested
                // components such as VALARM.
                let params = &raw_prop[prop_name.len()..];
                if prop_name.eq_ignore_ascii_case("SUMMARY") {
                    let new_summary = format!("{} [{}]", value.trim(), escaped_source);
                    result.push(format!(
                        "{}{}:{}",
                        &raw_prop[..prop_name.len()],
                        params,
                        new_summary
                    ));
                    continue;
                }
                if prop_name.eq_ignore_ascii_case("UID") {
                    let original_uid = value.trim();
                    let new_uid = format!("{}:{}", uid_namespace, original_uid);
                    result.push(format!(
                        "{}{}:{}",
                        &raw_prop[..prop_name.len()],
                        params,
                        new_uid
                    ));
                    continue;
                }
            }
        }
        result.push((*line).to_string());
    }

    result
}

pub fn combine_fetched_calendars(name: &str, fetched_calendars: &[(String, String)]) -> String {
    let mut combined_cal_string = String::new();
    let escaped_name = escape_ics_text(name);

    push_folded_line(&mut combined_cal_string, "BEGIN:VCALENDAR");
    push_folded_line(
        &mut combined_cal_string,
        &format!("PRODID:-//webcal-combiner//{}//EN", escaped_name),
    );
    push_folded_line(&mut combined_cal_string, "VERSION:2.0");
    push_folded_line(&mut combined_cal_string, &format!("NAME:{}", escaped_name));
    push_folded_line(
        &mut combined_cal_string,
        &format!("X-WR-CALNAME:{}", escaped_name),
    );

    // BTreeMap keeps timezone ordering deterministic across requests and processes.
    let mut all_timezones: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut all_events: Vec<Vec<String>> = Vec::new();

    // Count occurrences per source name so UIDs stay stable when sources are added,
    // removed, or reordered elsewhere in the list.
    let mut source_occurrences: BTreeMap<&str, usize> = BTreeMap::new();
    for (source_name, cal_text) in fetched_calendars.iter() {
        let source_idx = {
            let entry = source_occurrences.entry(source_name.as_str()).or_insert(0);
            let idx = *entry;
            *entry += 1;
            idx
        };
        let normalized = unfold_ics(cal_text);
        let lines: Vec<&str> = normalized.lines().collect();
        let mut i = 0;

        while i < lines.len() {
            if lines[i].eq_ignore_ascii_case("BEGIN:VTIMEZONE") {
                let start = i;
                let Some(relative_end) = lines[start + 1..]
                    .iter()
                    .position(|line| line.eq_ignore_ascii_case("END:VTIMEZONE"))
                else {
                    break;
                };
                let end = start + 1 + relative_end;
                let block = &lines[start..=end];
                if let Some(tzid) = extract_tzid(block) {
                    all_timezones
                        .entry(tzid.to_string())
                        .or_insert_with(|| block.iter().map(|line| (*line).to_string()).collect());
                }
                i = end + 1;
            } else if lines[i].eq_ignore_ascii_case("BEGIN:VEVENT") {
                let start = i;
                let Some(relative_end) = lines[start + 1..]
                    .iter()
                    .position(|line| line.eq_ignore_ascii_case("END:VEVENT"))
                else {
                    break;
                };
                let end = start + 1 + relative_end;
                all_events.push(modify_event_block(
                    &lines[start..=end],
                    source_name,
                    source_idx,
                ));
                i = end + 1;
            } else {
                i += 1;
            }
        }
    }

    for tz_lines in all_timezones.values() {
        for line in tz_lines {
            if !line.is_empty() {
                push_folded_line(&mut combined_cal_string, line);
            }
        }
    }

    for event_lines in &all_events {
        for line in event_lines {
            if !line.is_empty() {
                push_folded_line(&mut combined_cal_string, line);
            }
        }
    }

    push_folded_line(&mut combined_cal_string, "END:VCALENDAR");

    combined_cal_string
}

/// Computes a deterministic ETag for a combined iCalendar payload, ignoring
/// volatile `DTSTAMP` and `CREATED` lines that some upstream providers
/// regenerate on every request.
pub fn compute_etag(calendar_data: &str) -> String {
    let mut hasher = Sha256::new();
    let unfolded = unfold_ics(calendar_data);

    for line in unfolded.lines() {
        if let Some((raw_prop, _)) = split_content_line(line) {
            let prop_name = raw_prop.split(';').next().unwrap_or(raw_prop);
            if prop_name.eq_ignore_ascii_case("DTSTAMP")
                || prop_name.eq_ignore_ascii_case("CREATED")
            {
                continue;
            }
        }
        hasher.update(line.as_bytes());
        hasher.update(b"\n");
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(hex, "{:02x}", byte);
    }
    format!("\"{}\"", hex)
}

/// Checks whether an HTTP `If-None-Match` header value matches the given ETag.
pub fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let target = etag.trim().strip_prefix("W/").unwrap_or(etag.trim());
    if_none_match.split(',').any(|candidate| {
        let c = candidate.trim();
        c == "*" || c.strip_prefix("W/").unwrap_or(c) == target
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_source_name_to_plain_and_parameterized_summary() {
        let ics = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:1\r\n\
SUMMARY:Plain Event\r\n\
END:VEVENT\r\n\
BEGIN:VEVENT\r\n\
UID:2\r\n\
SUMMARY;LANGUAGE=en-us:New Year's Day\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let combined = combine_fetched_calendars(
            "Holidays",
            &[("Ontario Holidays".to_string(), ics.to_string())],
        );

        assert!(combined.contains("SUMMARY:Plain Event [Ontario Holidays]\r\n"));
        assert!(combined.contains("SUMMARY;LANGUAGE=en-us:New Year's Day [Ontario Holidays]\r\n"));
    }

    #[test]
    fn handles_lowercase_ics_properties_and_events() {
        let ics = "begin:vcalendar\r\n\
begin:vtimezone\r\n\
tzid:UTC\r\n\
end:vtimezone\r\n\
begin:vevent\r\n\
uid:abc\r\n\
summary:lowercase\r\n\
end:vevent\r\n\
end:vcalendar\r\n";

        let combined =
            combine_fetched_calendars("Lower", &[("Source".to_string(), ics.to_string())]);

        let lower = combined.to_ascii_lowercase();
        assert!(lower.contains("begin:vtimezone\r\n"));
        assert!(lower.contains("tzid:utc\r\n"));
        assert!(lower.contains("begin:vevent\r\n"));
        assert!(lower.contains("summary:lowercase [source]\r\n"));
        assert!(lower.contains("uid:source#0:abc\r\n"));
    }

    #[test]
    fn namespaces_uids_per_source() {
        let ics = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:same\r\n\
SUMMARY:Event\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let combined = combine_fetched_calendars(
            "All",
            &[
                ("Shared".to_string(), ics.to_string()),
                ("Shared".to_string(), ics.to_string()),
            ],
        );

        assert!(combined.contains("UID:Shared#0:same\r\n"));
        assert!(combined.contains("UID:Shared#1:same\r\n"));
    }

    #[test]
    fn orders_timezones_deterministically() {
        let tz_a = "BEGIN:VCALENDAR\r\n\
BEGIN:VTIMEZONE\r\n\
TZID:Europe/London\r\n\
END:VTIMEZONE\r\n\
END:VCALENDAR\r\n";
        let tz_b = "BEGIN:VCALENDAR\r\n\
BEGIN:VTIMEZONE\r\n\
TZID:America/New_York\r\n\
END:VTIMEZONE\r\n\
END:VCALENDAR\r\n";

        let combined = combine_fetched_calendars(
            "Cal",
            &[
                ("A".to_string(), tz_a.to_string()),
                ("B".to_string(), tz_b.to_string()),
            ],
        );

        let america = combined.find("TZID:America/New_York").unwrap();
        let europe = combined.find("TZID:Europe/London").unwrap();
        assert!(america < europe);
        assert_eq!(
            combined,
            combine_fetched_calendars(
                "Cal",
                &[
                    ("A".to_string(), tz_a.to_string()),
                    ("B".to_string(), tz_b.to_string()),
                ]
            )
        );
    }

    #[test]
    fn folds_long_lines_at_75_octets_without_breaking_utf8() {
        let long_summary = "É".repeat(100);
        let ics = format!(
            "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:long\r\n\
SUMMARY:{}\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n",
            long_summary
        );

        let combined = combine_fetched_calendars("Cal", &[("Source".to_string(), ics)]);

        assert!(combined.lines().all(|line| line.len() <= 75));
        assert!(combined.lines().any(|line| line.starts_with(' ')));
        let unfolded = unfold_ics(&combined);
        assert!(unfolded.contains(&format!("SUMMARY:{} [Source]", long_summary)));
    }

    #[test]
    fn etag_ignores_volatile_dtstamp_and_created() {
        let a = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:1\r\n\
DTSTAMP:20261229T000000Z\r\n\
CREATED:20261229T080000Z\r\n\
LAST-MODIFIED:20230724T000000Z\r\n\
SUMMARY:New Year's Day\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let b = "\
BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:1\r\n\
DTSTAMP:20261230T123456Z\r\n\
CREATED:20261230T080000Z\r\n\
LAST-MODIFIED:20230724T000000Z\r\n\
SUMMARY:New Year's Day\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let c = b.replace("New Year's Day", "Canada Day");

        assert_eq!(compute_etag(a), compute_etag(b));
        assert_ne!(compute_etag(a), compute_etag(&c));
    }

    #[test]
    fn etag_ignores_lowercase_volatile_properties() {
        let a = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\ndtstamp:20261229T000000Z\r\ncreated:20261229T080000Z\r\nSUMMARY:Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let b = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\ndtstamp:20261230T123456Z\r\ncreated:20261230T090000Z\r\nSUMMARY:Event\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

        assert_eq!(compute_etag(a), compute_etag(b));
    }

    #[test]
    fn etag_matching_handles_weak_multiple_and_wildcard() {
        let tag = "\"0123456789abcdef\"";
        assert!(etag_matches(tag, tag));
        assert!(etag_matches("W/\"0123456789abcdef\"", tag));
        assert!(etag_matches("\"other\", \"0123456789abcdef\"", tag));
        assert!(etag_matches("*", tag));
        assert!(!etag_matches("\"different\"", tag));
    }
    #[test]
    fn leaves_nested_valarm_summary_and_uid_untouched() {
        let ics = "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:event-1\r\n\
SUMMARY:Meeting\r\n\
BEGIN:VALARM\r\n\
ACTION:EMAIL\r\n\
SUMMARY:Reminder\r\n\
UID:alarm-1\r\n\
END:VALARM\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n";

        let combined = combine_fetched_calendars("Cal", &[("Source".to_string(), ics.to_string())]);

        assert!(combined.contains("SUMMARY:Meeting [Source]\r\n"));
        assert!(combined.contains("SUMMARY:Reminder\r\n"));
        assert!(combined.contains("UID:Source#0:event-1\r\n"));
        assert!(combined.contains("UID:alarm-1\r\n"));
        assert!(!combined.contains("Reminder [Source]"));
    }

    #[test]
    fn etag_ignores_folded_volatile_properties() {
        let long_param = "a".repeat(80);
        let ics_a = format!(
            "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
DTSTAMP;X-PAD={}:20261229T000000Z\r\n\
SUMMARY:Event\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n",
            long_param
        );
        let ics_b = ics_a.replace("20261229T000000Z", "20261230T123456Z");

        let combined_a =
            combine_fetched_calendars("Cal", &[("Source".to_string(), ics_a.to_string())]);
        let combined_b =
            combine_fetched_calendars("Cal", &[("Source".to_string(), ics_b.to_string())]);

        assert!(combined_a.lines().any(|line| line.starts_with(' ')));
        assert_eq!(compute_etag(&combined_a), compute_etag(&combined_b));
    }

    #[test]
    fn uid_namespace_stable_when_sources_added_or_reordered() {
        let ics = |uid: &str| {
            format!(
                "BEGIN:VCALENDAR\r\n\
BEGIN:VEVENT\r\n\
UID:{}\r\n\
SUMMARY:E\r\n\
END:VEVENT\r\n\
END:VCALENDAR\r\n",
                uid
            )
        };

        let before = combine_fetched_calendars("Cal", &[("A".to_string(), ics("1"))]);
        let after = combine_fetched_calendars(
            "Cal",
            &[("Z".to_string(), ics("9")), ("A".to_string(), ics("1"))],
        );

        assert!(before.contains("UID:A#0:1\r\n"));
        assert!(after.contains("UID:A#0:1\r\n"));
    }
}
