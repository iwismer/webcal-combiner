use crate::config::SourceCalendar;
use anyhow::{Context, Result};
use moka::future::Cache;
use regex::Regex;
use std::sync::Arc;
use std::time::Duration;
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
        // Check cache first
        if let Some(ref cache) = self.cache {
            if let Some(cached) = cache.get(url).await {
                tracing::debug!("Cache hit for URL: {}", url);
                return Ok(cached);
            }
        }

        tracing::debug!("Fetching calendar from URL: {}", url);

        let response = timeout(
            Duration::from_secs(self.config.request_timeout_seconds),
            self.client.get(url).send(),
        )
        .await
        .context("Request timed out")?
        .context("Failed to send request")?;

        let status = response.status();
        if !status.is_success() {
            anyhow::bail!("HTTP error: {} for URL: {}", status, url);
        }

        let body = response
            .text()
            .await
            .context("Failed to read response body")?;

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
        // Fetch all calendars in parallel
        let fetch_tasks: Vec<_> = calendars
            .iter()
            .map(|cal| {
                let service = self.clone();
                let url = cal.url.clone();
                let cal_name = cal.name.clone();
                tokio::spawn(async move {
                    service
                        .fetch_calendar(&url)
                        .await
                        .context(format!("Failed to fetch calendar: {}", cal_name))
                })
            })
            .collect();

        // Wait for all fetches to complete
        let mut fetched_calendars = Vec::new();
        for (idx, task) in fetch_tasks.into_iter().enumerate() {
            let result = task.await.context("Task panicked")?;
            fetched_calendars.push((calendars[idx].name.clone(), result?));
        }

        Ok(combine_fetched_calendars(name, &fetched_calendars))
    }

    pub async fn combine_all_calendars(&self, calendars: &[SourceCalendar]) -> Result<String> {
        self.generate_combined_calendar("all-calendars", calendars)
            .await
    }
}

pub fn combine_fetched_calendars(name: &str, fetched_calendars: &[(String, String)]) -> String {
    // --- String-based merging ---
    let mut combined_cal_string = String::new();
    combined_cal_string.push_str("BEGIN:VCALENDAR\r\n");
    combined_cal_string.push_str(&format!("PRODID:{}\r\n", name));
    combined_cal_string.push_str("VERSION:2.0\r\n");
    combined_cal_string.push_str(&format!("NAME:{}\r\n", name));
    combined_cal_string.push_str(&format!("X-WR-CALNAME:{}\r\n", name));

    let mut all_timezones = std::collections::HashMap::new();
    let mut all_events = Vec::new();

    let unfold_re = Regex::new(r"\r?\n[ \t]").unwrap();
    let re_tz = Regex::new(r"(?ms)BEGIN:VTIMEZONE.*?END:VTIMEZONE").unwrap();
    let re_event = Regex::new(r"(?ms)BEGIN:VEVENT.*?END:VEVENT").unwrap();
    let re_summary = Regex::new(r"(?m)^SUMMARY((?:;[^:]*)?):(.*)").unwrap();
    let re_tzid = Regex::new(r"TZID:(.*)").unwrap();

    for (source_name, cal_text) in fetched_calendars {
        // Pre-process to "unfold" long lines and normalize all line endings to \n
        let unfolded_cal_text = unfold_re.replace_all(cal_text, "");
        let normalized_cal_text = unfolded_cal_text.replace("\r\n", "\n");

        // Extract timezones
        for cap in re_tz.captures_iter(&normalized_cal_text) {
            let tz_text = cap.get(0).unwrap().as_str();
            if let Some(tzid_match) = re_tzid.captures(tz_text) {
                let tzid = tzid_match.get(1).unwrap().as_str().trim();
                all_timezones
                    .entry(tzid.to_string())
                    .or_insert_with(|| tz_text.to_string());
            }
        }

        // Extract and modify events
        for cap in re_event.captures_iter(&normalized_cal_text) {
            let event_text = cap.get(0).unwrap().as_str();
            let new_event_text = if let Some(summary_match) = re_summary.captures(event_text) {
                let params = summary_match.get(1).map(|m| m.as_str()).unwrap_or("");
                let original_summary = summary_match.get(2).unwrap().as_str().trim();
                let new_summary =
                    format!("SUMMARY{}:{} [{}]", params, original_summary, source_name);
                event_text.replacen(summary_match.get(0).unwrap().as_str(), &new_summary, 1)
            } else {
                event_text.to_string()
            };
            all_events.push(new_event_text);
        }
    }

    // Append unique timezones, ensuring CRLF endings
    for tz_text in all_timezones.values() {
        combined_cal_string.push_str(&tz_text.trim().replace('\n', "\r\n"));
        combined_cal_string.push_str("\r\n");
    }

    // Append events, ensuring CRLF endings
    for event_text in &all_events {
        combined_cal_string.push_str(&event_text.trim().replace('\n', "\r\n"));
        combined_cal_string.push_str("\r\n");
    }

    combined_cal_string.push_str("END:VCALENDAR\r\n");

    combined_cal_string
}

/// Computes a deterministic ETag for a combined iCalendar payload, ignoring
/// volatile `DTSTAMP` and `CREATED` lines that some upstream providers
/// regenerate on every request.
pub fn compute_etag(calendar_data: &str) -> String {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001b3;

    let mut hash = FNV_OFFSET_BASIS;
    for raw_line in calendar_data.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.starts_with("DTSTAMP:")
            || line.starts_with("DTSTAMP;")
            || line.starts_with("CREATED:")
            || line.starts_with("CREATED;")
        {
            continue;
        }
        for &b in line.as_bytes() {
            hash ^= b as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash ^= b'\n' as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }

    format!("\"{:016x}\"", hash)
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
    fn etag_matching_handles_weak_multiple_and_wildcard() {
        let tag = "\"0123456789abcdef\"";
        assert!(etag_matches(tag, tag));
        assert!(etag_matches("W/\"0123456789abcdef\"", tag));
        assert!(etag_matches("\"other\", \"0123456789abcdef\"", tag));
        assert!(etag_matches("*", tag));
        assert!(!etag_matches("\"different\"", tag));
    }
}
