use std::sync::Arc;

use axum::Router;
use axum::http::HeaderMap;
use axum::routing::get;
use tokio::net::TcpListener;

mod google;

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let address = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8080".into());
    let listener = TcpListener::bind(address).await?;
    let app = Router::new()
        .route(
            "/search",
            get(|headers: HeaderMap| async move {
                if google::has_session(&headers) {
                    google::results()
                } else {
                    google::to_sorry()
                }
            }),
        )
        .merge(google::sorry_routes(Arc::default()));
    axum::serve(listener, app).await
}
