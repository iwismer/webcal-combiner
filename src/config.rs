use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;

#[derive(Deserialize, Clone)]
pub struct SourceCalendar {
    pub name: String,
    pub description: String,
    pub url: String,
}

impl fmt::Debug for SourceCalendar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceCalendar")
            .field("name", &self.name)
            .field("description", &self.description)
            .field("url", &redact_url(&self.url))
            .finish()
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct CalendarGroup {
    pub name: String,
    pub calendars: Vec<SourceCalendar>,
}

#[derive(Deserialize, Clone)]
pub struct Config {
    pub key: String,
    pub url: String,
    #[serde(default = "default_server_port")]
    pub server_port: u16,
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl_seconds: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_seconds: u64,
    pub calendars: Vec<CalendarGroup>,
    #[serde(skip)]
    pub calendar_map: HashMap<String, Vec<SourceCalendar>>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("key", &"<redacted>")
            .field("url", &redact_url(&self.url))
            .field("server_port", &self.server_port)
            .field("cache_ttl_seconds", &self.cache_ttl_seconds)
            .field("request_timeout_seconds", &self.request_timeout_seconds)
            .field("calendars", &self.calendars)
            .field("calendar_map", &self.calendar_map)
            .finish()
    }
}

fn default_server_port() -> u16 {
    5000
}

fn default_cache_ttl() -> u64 {
    300
}

fn default_request_timeout() -> u64 {
    30
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let content =
            fs::read_to_string(path).context(format!("Failed to read config file: {}", path))?;

        let mut config: Config =
            serde_json::from_str(&content).context("Failed to parse config.json")?;

        // If WEBCAL_KEY environment variable is set, use it instead of config.json key
        if let Ok(env_key) = std::env::var("WEBCAL_KEY") {
            config.key = env_key;
        }

        config.validate()?;

        // Pre-compute the calendar map
        config.calendar_map = config
            .calendars
            .iter()
            .map(|group| (group.name.clone(), group.calendars.clone()))
            .collect();

        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        if self.key.is_empty() {
            bail!("Config key must not be empty");
        }
        if self.url.trim().is_empty() {
            bail!("Config url must not be empty");
        }
        if self.server_port == 0 {
            bail!("server_port must be greater than 0");
        }
        if self.cache_ttl_seconds == 0 {
            bail!("cache_ttl_seconds must be greater than 0");
        }
        if self.request_timeout_seconds == 0 {
            bail!("request_timeout_seconds must be greater than 0");
        }

        let mut group_names = HashSet::new();
        for group in &self.calendars {
            validate_label(&group.name, "calendar group")?;
            if group.name == "all-calendars" {
                bail!("Calendar group name 'all-calendars' is reserved");
            }
            if !group_names.insert(group.name.as_str()) {
                bail!("Duplicate calendar group name: {}", group.name);
            }

            let mut source_names = HashSet::new();
            for calendar in &group.calendars {
                validate_label(&calendar.name, "source calendar")?;
                if !source_names.insert(calendar.name.as_str()) {
                    bail!(
                        "Duplicate source calendar name '{}' in group '{}'",
                        calendar.name,
                        group.name
                    );
                }
                if calendar.url.trim().is_empty() {
                    bail!(
                        "Source calendar '{}' in group '{}' has an empty url",
                        calendar.name,
                        group.name
                    );
                }
            }
        }

        Ok(())
    }

    pub fn get_calendar_map(&self) -> &HashMap<String, Vec<SourceCalendar>> {
        &self.calendar_map
    }

    pub fn get_all_calendars(&self) -> Vec<SourceCalendar> {
        self.calendars
            .iter()
            .flat_map(|group| group.calendars.clone())
            .collect()
    }
}

fn validate_label(name: &str, kind: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("{kind} name must not be empty");
    }
    if name.chars().any(char::is_control) {
        bail!("{kind} name contains control characters");
    }
    Ok(())
}

/// Removes query strings, fragments, and URL userinfo before a URL is logged or displayed.
pub fn redact_url(url: &str) -> String {
    let mut redacted = url.split(['?', '#']).next().unwrap_or(url).to_string();

    if let Some(scheme_end) = redacted.find("://").map(|idx| idx + 3) {
        let authority_end = redacted[scheme_end..]
            .find('/')
            .map(|idx| scheme_end + idx)
            .unwrap_or(redacted.len());
        if let Some(at) = redacted[scheme_end..authority_end].rfind('@') {
            redacted.replace_range(scheme_end..scheme_end + at + 1, "");
        }
    }

    redacted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample_config() -> Config {
        Config {
            key: "secret-key".to_string(),
            url: "https://cal.example.com".to_string(),
            server_port: 5000,
            cache_ttl_seconds: 300,
            request_timeout_seconds: 30,
            calendars: vec![CalendarGroup {
                name: "Hockey".to_string(),
                calendars: vec![SourceCalendar {
                    name: "NHL".to_string(),
                    description: "2024".to_string(),
                    url: "https://api.nhl.com/ical?token=secret".to_string(),
                }],
            }],
            calendar_map: HashMap::new(),
        }
    }

    #[test]
    fn redacts_query_fragment_and_userinfo() {
        assert_eq!(
            redact_url("https://api.example.com/ical?token=secret#frag"),
            "https://api.example.com/ical"
        );
        assert_eq!(
            redact_url("https://user:pass@example.com/path?token=secret"),
            "https://example.com/path"
        );
        assert_eq!(
            redact_url("https://example.com/path"),
            "https://example.com/path"
        );
    }

    #[test]
    fn debug_output_redacts_config_key_and_source_urls() {
        let config = sample_config();
        let debug = format!("{:?}", config);
        assert!(!debug.contains("secret-key"));
        assert!(!debug.contains("token=secret"));
    }

    #[test]
    fn validates_config() {
        assert!(sample_config().validate().is_ok());

        let mut empty_key = sample_config();
        empty_key.key.clear();
        assert!(empty_key.validate().is_err());

        let mut duplicate_group = sample_config();
        duplicate_group
            .calendars
            .push(duplicate_group.calendars[0].clone());
        assert!(duplicate_group.validate().is_err());

        let mut reserved_group = sample_config();
        reserved_group.calendars[0].name = "all-calendars".to_string();
        assert!(reserved_group.validate().is_err());

        let mut duplicate_source = sample_config();
        let source = duplicate_source.calendars[0].calendars[0].clone();
        duplicate_source.calendars[0].calendars.push(source);
        assert!(duplicate_source.validate().is_err());

        let mut control_name = sample_config();
        control_name.calendars[0].name = "Bad\nName".to_string();
        assert!(control_name.validate().is_err());
    }
}
