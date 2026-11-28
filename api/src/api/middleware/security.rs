use axum::{extract::Request, http::header, middleware::Next, response::Response};

pub async fn security_headers(req: Request, next: Next) -> Response {
    // 1. Reject TRACE and TRACK methods (OWASP Finding: Proxy Disclosure)
    let method = req.method();
    if method == "TRACE" || method == "TRACK" {
        return axum::response::Response::builder()
            .status(axum::http::StatusCode::METHOD_NOT_ALLOWED)
            .body(axum::body::Body::empty())
            .unwrap();
    }

    let is_docs =
        req.uri().path().starts_with("/swagger-ui") || req.uri().path().starts_with("/api-docs");

    let mut response = next.run(req).await;
    let headers = response.headers_mut();

    // Clickjacking defense
    headers.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("SAMEORIGIN"),
    );

    // HSTS: 1 year, include subdomains
    headers.insert(
        header::STRICT_TRANSPORT_SECURITY,
        header::HeaderValue::from_static("max-age=31536000; includeSubDomains"),
    );

    // Content Security Policy: strict for API JSON responses, permissive only for Swagger docs
    let csp_value = if is_docs {
        "default-src 'self' 'unsafe-inline' 'unsafe-eval'; img-src 'self' data:; frame-ancestors 'self'"
    } else {
        "default-src 'self'; frame-ancestors 'self'"
    };
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(csp_value),
    );

    // Referrer Policy
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("strict-origin-when-cross-origin"),
    );

    // Permissions Policy
    headers.insert(
        header::HeaderName::from_static("permissions-policy"),
        header::HeaderValue::from_static("camera=(), microphone=(), geolocation=(), payment=()"),
    );

    // Prevent Flash/PDF from accessing content
    headers.insert(
        header::HeaderName::from_static("x-permitted-cross-domain-policies"),
        header::HeaderValue::from_static("master-only"),
    );

    // Prevent MIME sniffing
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );

    // Site Isolation
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        header::HeaderValue::from_static("same-site"),
    );

    // Suppress fingerprinting
    headers.insert(
        header::SERVER,
        header::HeaderValue::from_static("rust-file-backend"),
    );

    // Cache-Control / Pragma / Expires only when handler did not set explicit Cache-Control
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-cache, no-store, must-revalidate"),
        );
        if !headers.contains_key(header::PRAGMA) {
            headers.insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
        }
        if !headers.contains_key(header::EXPIRES) {
            headers.insert(header::EXPIRES, header::HeaderValue::from_static("0"));
        }
    }

    response
}
