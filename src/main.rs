mod calendar;
mod config;

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use calendar::CalendarService;
use config::Config;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Clone)]
struct AppState {
    config: Arc<Config>,
    calendar_service: CalendarService,
}

#[tokio::main]
async fn main() {
    // Initialize tracing
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "webcal_combiner=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = match Config::load("config.json") {
        Ok(config) => {
            tracing::info!("Configuration loaded successfully");
            Arc::new(config)
        }
        Err(e) => {
            tracing::error!("Failed to load config.json: {:?}", e);
            std::process::exit(1);
        }
    };

    // Check if caching is enabled
    let enable_cache = env_flag("ENABLE_CACHE", false);

    if enable_cache {
        tracing::info!(
            "Calendar caching is ENABLED ({} second TTL)",
            config.cache_ttl_seconds
        );
    } else {
        tracing::info!("Calendar caching is DISABLED");
    }

    // Create calendar service
    let calendar_service = CalendarService::new(enable_cache, Arc::clone(&config));

    // Create shared state
    let state = AppState {
        config,
        calendar_service,
    };

    // Get server port
    let server_port = state.config.server_port;

    // Build router
    let app = Router::new()
        .route("/", get(health_check))
        .route("/listing", get(listing))
        .route("/calendar/{key}/{cal_name}", get(get_calendar))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::SERVER,
            header::HeaderValue::from_static("webcal-combiner-rust"),
        ))
        .with_state(state);

    // Start server
    let addr = format!("0.0.0.0:{}", server_port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!("Failed to bind to port {}: {:?}", server_port, e);
            std::process::exit(1);
        }
    };

    tracing::info!("Server listening on {}", addr);

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!("Server failed to start: {:?}", e);
        std::process::exit(1);
    }
}

fn env_flag(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => {
                tracing::warn!("Ignoring invalid boolean value for {}: {:?}", name, value);
                default
            }
        },
        Err(_) => default,
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {}
            Err(err) => {
                tracing::error!("Failed to install Ctrl+C handler: {}", err);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::error!("Failed to install SIGTERM handler: {}", err);
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

async fn health_check() -> impl IntoResponse {
    ""
}

async fn listing(State(state): State<AppState>) -> impl IntoResponse {
    let mut output = String::new();

    for group in &state.config.calendars {
        output.push_str(&format!(
            "{}: {}/calendar/{{key}}/{}\n",
            group.name, state.config.url, group.name
        ));

        for cal in &group.calendars {
            output.push_str(&format!(
                "  - {} ({}): {}\n",
                cal.name, cal.description, cal.url
            ));
        }

        output.push('\n');
    }

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        output,
    )
}

fn sanitize_filename(filename: &str) -> String {
    let stem = filename
        .strip_suffix(".ics")
        .or_else(|| filename.strip_suffix(".ICS"))
        .unwrap_or(filename);
    let mut sanitized = String::with_capacity(stem.len().min(96));
    for ch in stem.chars() {
        if sanitized.len() >= 96 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }

    let trimmed = sanitized.trim_matches(|ch| ch == '.' || ch == '_');
    if trimmed.is_empty() {
        return "calendar.ics".to_string();
    }
    format!("{}.ics", trimmed)
}

fn calendar_response(req_headers: &HeaderMap, filename: &str, calendar_data: String) -> Response {
    let etag = calendar::compute_etag(&calendar_data);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&etag).expect("hex ETag is a valid header value"),
    );

    if req_headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|inm| calendar::etag_matches(inm, &etag))
    {
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }

    let safe_filename = sanitize_filename(filename);
    let content_disposition = format!("attachment; filename=\"{}\"", safe_filename);
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/calendar; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&content_disposition)
            .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"calendar.ics\"")),
    );

    (StatusCode::OK, headers, calendar_data).into_response()
}

async fn get_calendar(
    State(state): State<AppState>,
    Path((key, cal_name)): Path<(String, String)>,
    req_headers: HeaderMap,
) -> Response {
    // Constant-time comparison for key validation
    let key_valid: bool = key.as_bytes().ct_eq(state.config.key.as_bytes()).into();

    if !key_valid {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    // Handle "all-calendars" special case
    if cal_name == "all-calendars" {
        let all_calendars = state.config.get_all_calendars();

        match state
            .calendar_service
            .combine_all_calendars(&all_calendars)
            .await
        {
            Ok(calendar_data) => {
                calendar_response(&req_headers, "all-calendars.ics", calendar_data)
            }
            Err(e) => {
                tracing::error!("Failed to generate all-calendars: {:?}", e);
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to generate calendar: {}", e),
                )
                    .into_response()
            }
        }
    } else {
        // Get specific calendar
        let calendar_map = state.config.get_calendar_map();

        match calendar_map.get(&cal_name) {
            Some(calendars) => {
                match state
                    .calendar_service
                    .generate_combined_calendar(&cal_name, calendars)
                    .await
                {
                    Ok(calendar_data) => {
                        let filename = format!("{}.ics", cal_name);
                        calendar_response(&req_headers, &filename, calendar_data)
                    }
                    Err(e) => {
                        tracing::error!("Failed to generate calendar '{}': {:?}", cal_name, e);
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Failed to generate calendar: {}", e),
                        )
                            .into_response()
                    }
                }
            }
            None => (
                StatusCode::NOT_FOUND,
                format!("Calendar '{}' not found", cal_name),
            )
                .into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_filename_handles_extension_fallback_and_truncation() {
        assert_eq!(sanitize_filename("all-calendars.ics"), "all-calendars.ics");
        assert_eq!(sanitize_filename("!!!.ics"), "calendar.ics");
        assert_eq!(sanitize_filename("...ics"), "calendar.ics");
        assert_eq!(sanitize_filename("My Cal/endar.ics"), "My_Cal_endar.ics");
        assert_eq!(sanitize_filename("Calendar"), "Calendar.ics");

        let long = format!("{}.ics", "a".repeat(150));
        let out = sanitize_filename(&long);
        assert_eq!(out.len(), 100);
        assert!(out.ends_with(".ics"));
    }
}
