//! Classificazione di una risposta già ricevuta. Non aggira controlli.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageKind {
    Browser,
    Parking,
    Login,
    Forbidden,
    Document,
}

pub fn page_kind(status: u16, body: &str) -> PageKind {
    let mut end = body.len().min(65_536);
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let sample = &body[..end];
    let lower = sample.to_ascii_lowercase();
    if [
        "<title>just a moment",
        "<title>attention required",
        "<title>checking your browser",
        "cf-browser-verification",
        "/cdn-cgi/challenge-platform/",
        "cf-turnstile",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return PageKind::Browser;
    }
    if [
        "domain for sale",
        "this domain is parked",
        "buy this domain",
        "sedoparking",
        "parkingcrew",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return PageKind::Parking;
    }
    if lower.contains("redirecttologin")
        || lower.contains("type=\"password\"")
        || lower.contains("name=\"password\"")
    {
        return PageKind::Login;
    }
    if matches!(status, 401 | 403 | 429 | 451) {
        return PageKind::Forbidden;
    }
    PageKind::Document
}

pub fn catalog_matches(body: &str, markers: &[String]) -> bool {
    !markers.is_empty()
        && page_kind(200, body) == PageKind::Document
        && markers.iter().all(|marker| {
            !marker.is_empty() && body.to_ascii_lowercase().contains(&marker.to_ascii_lowercase())
        })
}

pub fn decision_name(kind: PageKind) -> &'static str {
    match kind {
        PageKind::Browser => "verifica_browser",
        PageKind::Parking => "parking",
        PageKind::Login => "login",
        PageKind::Forbidden => "http_403",
        PageKind::Document => "http_generico",
    }
}

/// Marcatori dei cataloghi pubblici già descritti dal profilo. Nessun dominio.
pub fn builtin_markers(profile: &str) -> &'static [&'static str] {
    match profile {
        "archive" => &[r#""numFound""#, r#""docs""#],
        "arte" => &[r#""programs""#],
        "pluto" | "plutotv" => &[r#""timelines""#],
        _ => &[],
    }
}
