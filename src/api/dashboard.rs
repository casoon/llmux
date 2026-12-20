//! Eingebettetes Web-Dashboard (`dist/dashboard`, via `rust-embed`).

use axum::{
    http::{header, StatusCode, Uri},
    response::{IntoResponse, Response},
};

/// Statisch eingebettete Dashboard-Build-Ausgabe (`dist/dashboard`), zur Compile-Zeit
/// ins Binary aufgenommen — kein Node zur Laufzeit nötig (#20).
#[derive(rust_embed::RustEmbed)]
#[folder = "dist/dashboard"]
struct DashboardAssets;

const DASHBOARD_NOT_BUILT: &str = "<!doctype html><meta charset=utf-8><title>llmux</title>\
<body style=\"font-family:system-ui;background:#111;color:#ddd;padding:2rem\">\
<h1>llmux dashboard not built</h1><p>Run <code>npm install &amp;&amp; npm run build</code> \
before building the binary to embed the dashboard. The proxy and Stats API are unaffected.</p>";

/// Content-Type aus der Dateiendung (die Astro-Ausgabe ist html/css/js plus ggf. Assets).
fn asset_mime(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("json") | Some("map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

fn dashboard_index() -> Response {
    match DashboardAssets::get("index.html") {
        Some(f) => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            f.data.into_owned(),
        )
            .into_response(),
        None => (
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            DASHBOARD_NOT_BUILT,
        )
            .into_response(),
    }
}

/// Liefert das eingebettete Dashboard: `/` und seitenartige Pfade → `index.html`,
/// vorhandene Asset-Dateien mit passendem MIME, fehlende Asset-Dateien → 404.
pub(super) async fn serve_dashboard(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.is_empty() {
        return dashboard_index();
    }
    match DashboardAssets::get(path) {
        Some(f) => ([(header::CONTENT_TYPE, asset_mime(path))], f.data.into_owned()).into_response(),
        // Fehlende Datei mit Endung -> 404; seitenartiger Pfad -> Index (Single-Page).
        None if path.contains('.') => StatusCode::NOT_FOUND.into_response(),
        None => dashboard_index(),
    }
}

