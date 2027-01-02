//! CommonsHelper: reading a file page from another wiki and building the
//! Commons description page.
//!
//! The front-end calls `/commonshelper/translate` with the same parameters
//! the PHP tool took, then uploads the result through the shared API.

mod data;
mod source;
mod text;

pub use data::Catalog;

use crate::state::AppState;
use crate::web::{Params, json};
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// Registers the CommonsHelper translation routes.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/commonshelper/translate", get(handler).post(handler))
        .route("/commonshelper/translate.php", get(handler).post(handler))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Request {
    image: String,
    language: String,
    lang: String,
    project: String,
    newname: String,
    remove_categories: String,
}

async fn handler(State(state): State<Arc<AppState>>, Params(request): Params<Request>) -> Response {
    let image = request.image.trim().to_string();
    let language = [&request.language, &request.lang]
        .into_iter()
        .map(|value| value.trim().to_lowercase())
        .find(|value| !value.is_empty())
        .unwrap_or_else(|| "en".to_string());
    let project = request.project.trim();
    let project = if project.is_empty() {
        "wikipedia".to_string()
    } else {
        project.to_lowercase()
    };
    if image.is_empty() {
        return bad_request("No image name given");
    }
    // File names cannot contain pipes; rejecting them also keeps one title
    // from injecting several into the source wiki's API query.
    if image.contains('|') || image.len() > 255 {
        return bad_request("Invalid image name");
    }
    if !language
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        || !project.chars().all(|c| c.is_ascii_lowercase())
    {
        return bad_request("Invalid language or project");
    }
    let categories = match request.remove_categories.trim() {
        "" | "0" => text::Categories::Keep,
        _ => text::Categories::Remove,
    };

    let source = match source::fetch(&state.http, &image, &language, &project).await {
        Ok(source) => source,
        Err(e) => {
            tracing::warn!("reading {image} from {language}.{project} failed: {e}");
            return bad_request("Could not read the file page from the source wiki");
        }
    };
    if !source.exists {
        return json(json!({
            "error": format!("Image \"{image}\" does not exist on {language}.{project}!"),
            "exists": false,
        }))
        .into_response();
    }
    let newname = match request.newname.trim() {
        "" => image.clone(),
        newname => newname.to_string(),
    };
    let built = match text::build(
        &state.http,
        &state.helper,
        &source,
        &image,
        &language,
        &project,
        categories,
    )
    .await
    {
        Ok(built) => built,
        Err(error) => return bad_request(&error),
    };
    json(json!({
        "error": "OK",
        "text": built.text,
        "is_good": built.is_good,
        "warnings": built.warnings,
        "image": image,
        "language": language,
        "project": project,
        "newname": newname,
        "source_url": source.source_url(),
        "size": source.size_description(),
        "exists": true,
    }))
    .into_response()
}

fn bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, json(json!({"error": message}))).into_response()
}

#[cfg(test)]
mod tests {
    use crate::web::test_support::get;

    #[tokio::test]
    async fn rejects_missing_images_and_bad_wikis() {
        assert_eq!(get("/commonshelper/translate").await.status.as_u16(), 400);
        let bad = get("/commonshelper/translate?image=X.jpg&language=en&project=evil1").await;
        assert_eq!(bad.status.as_u16(), 400);
        assert!(bad.body.contains("Invalid language or project"));

        let bad = get("/commonshelper/translate.php?image=X.jpg&language=en!").await;
        assert_eq!(bad.status.as_u16(), 400);
        assert!(bad.body.contains("Invalid language or project"));

        let bad = get("/commonshelper/translate?image=A.jpg%7CB.jpg").await;
        assert_eq!(bad.status.as_u16(), 400);
        assert!(bad.body.contains("Invalid image name"));
    }
}
