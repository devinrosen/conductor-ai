use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::error::ApiError;
use crate::error_shape::with_error_shape;
use crate::openapi::ApiDoc;
use crate::routes::api_router;
use crate::state::AppState;

/// The API routes, the OpenAPI document with its Swagger page, and the 404 fallback, shared by
/// the server and its tests.
pub fn app_router() -> Router<AppState> {
    with_error_shape(api_router())
        .merge(SwaggerUi::new("/api/docs").url("/api/openapi.json", ApiDoc::openapi()))
        .fallback(not_found)
}

/// True for `/api` and anything under `/api/`, but not `/apiary` or `/api-docs`.
fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// Fallback for requests no route matches: a JSON 404 under `/api`, a plain 404 elsewhere.
pub(crate) async fn not_found(method: Method, uri: Uri) -> Response {
    // Clients read the JSON body to tell that a route is missing. Echo the path
    // only (not the query string) so query values aren't reflected back.
    if is_api_path(uri.path()) {
        return ApiError::NoSuchRoute(format!("no such API route: {method} {}", uri.path()))
            .into_response();
    }
    StatusCode::NOT_FOUND.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header;

    async fn body_json(resp: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn is_api_path_cases() {
        assert!(is_api_path("/api"));
        assert!(is_api_path("/api/"));
        assert!(is_api_path("/api/notifications"));
        assert!(!is_api_path("/apiary"));
        assert!(!is_api_path("/api-docs"));
        assert!(!is_api_path("/runs/abc"));
        assert!(!is_api_path("/"));
    }

    #[tokio::test]
    async fn unknown_api_route_returns_json_404() {
        let resp = not_found(Method::GET, "/api/notifications".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let body = body_json(resp).await;
        let message = "no such API route: GET /api/notifications";
        assert_eq!(
            body,
            serde_json::json!({
                "code": "no_such_route",
                "message": message,
                "ids": [],
                "error": message,
            })
        );
    }

    #[tokio::test]
    async fn unknown_api_route_names_the_method() {
        let resp = not_found(Method::POST, "/api/nope?token=secret".parse().unwrap()).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = body_json(resp).await;
        assert_eq!(body["code"], "no_such_route");
        assert_eq!(body["message"], "no such API route: POST /api/nope");
        assert_eq!(body["error"], "no such API route: POST /api/nope");
    }

    #[tokio::test]
    async fn non_api_paths_return_plain_404() {
        for path in ["/", "/runs/01ABC", "/apiary"] {
            let resp = not_found(Method::GET, path.parse().unwrap()).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{path}");
            assert!(resp.headers().get(header::CONTENT_TYPE).is_none(), "{path}");
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(body.is_empty(), "{path}");
        }
    }
}
