use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{AppendHeaders, Html, IntoResponse, Response};
use axum::routing::{get, post};

pub fn has_session(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .any(|cookie| cookie.trim() == "fixture-session=1")
}

pub fn results() -> Response {
    Html(include_str!("../../fixtures/google/results.html")).into_response()
}

pub fn to_sorry() -> Response {
    (
        StatusCode::FOUND,
        [(
            header::LOCATION,
            "/sorry/index?continue=fixture-query&q=fixture-token#fragment",
        )],
    )
        .into_response()
}

pub fn sorry_routes(inputs: Arc<AtomicUsize>) -> Router {
    let challenge = include_str!("../../fixtures/google/sorry.html").replacen(
        "</form>",
        r#"<button id="solve">Solve (local test)</button></form>
<script>
for (const event of ['pointerdown', 'click', 'keydown', 'input']) {
    addEventListener(event, () => navigator.sendBeacon('/input'), true);
}
</script>"#,
        1,
    );
    Router::new()
        .route(
            "/sorry/index",
            get(move || async move { (StatusCode::TOO_MANY_REQUESTS, Html(challenge)) }).post(
                || async {
                    (
                        StatusCode::FOUND,
                        AppendHeaders([
                            (header::LOCATION, "/search?q=solved"),
                            (
                                header::SET_COOKIE,
                                "GOOGLE_ABUSE_EXEMPTION=ID=fixture; Max-Age=2; Path=/",
                            ),
                            (header::SET_COOKIE, "fixture-session=1; Path=/"),
                        ]),
                    )
                },
            ),
        )
        .route(
            "/input",
            post(move || {
                inputs.fetch_add(1, Ordering::SeqCst);
                async { StatusCode::NO_CONTENT }
            }),
        )
}
