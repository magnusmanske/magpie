//! The shared upload API, at `/api.php` and `/api`.
//!
//! It keeps the request and response shape of `magnustools/public_html/oauth_uploader.php`,
//! which all four PHP transfer tools call, and adds the Flickr2Commons
//! bookkeeping actions. Authentication is one OAuth login for the whole
//! service, kept in an encrypted cookie under `/`.

mod flickr;
mod user;

use crate::state::AppState;
use crate::web::{AppError, Params, SameOrigin, jsonp};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum_extra::extract::PrivateCookieJar;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use wikimisc::oauth1::Session;

/// One login for every tool; the cookie is sent with each tool's requests.
const SESSION: Session = Session {
    name: "magpie_auth",
    path: "/",
};
const NOT_AUTHORIZED: &str = "You have not authorised this tool yet; log in at /";
/// Upload warnings refused with `blockwarnings=1`: the identical file is
/// already on Commons, or was deleted before.
const DEFAULT_BLOCKING_WARNINGS: &[&str] = &["duplicate", "duplicate-archive"];

/// Registers the shared upload API routes.
pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api.php", get(handler).post(handler))
        .route("/api", get(handler).post(handler))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Request {
    action: Option<String>,
    botmode: Option<String>,
    callback: Option<String>,
    site: Option<String>,
    page: String,
    text: String,
    summary: String,
    basetimestamp: String,
    url: String,
    newfile: String,
    desc: String,
    comment: String,
    ignorewarnings: Option<String>,
    blockwarnings: Option<String>,
    params: String,
    oauth_verifier: Option<String>,
    oauth_token: Option<String>,
    /// Flickr bookkeeping: a JSON object of owners and file ids.
    data: String,
    /// Flickr bookkeeping: a JSON array of file names.
    filenames: String,
    /// Change tags for the upload log entry, `|`- or `,`-separated.
    tags: String,
}

impl Request {
    fn botmode(&self) -> bool {
        flag(self.botmode.as_deref())
    }

    fn blocking_warnings(&self) -> Vec<String> {
        blocking_warnings(self.blockwarnings.as_deref())
    }

    fn ignore_warnings(&self) -> bool {
        flag(self.ignorewarnings.as_deref())
    }

    /// Valid change tags from `tags`, de-duplicated.
    fn change_tags(&self) -> Vec<String> {
        let mut tags: Vec<String> = Vec::new();
        for tag in self.tags.split(['|', ',']) {
            let tag = tag.trim();
            if !is_valid_tag(tag) || tags.iter().any(|existing| existing == tag) {
                continue;
            }
            tags.push(tag.to_string());
        }
        tags
    }
}

/// Handles `/api.php` and `/api`.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Params(request): Params<Request>,
) -> Result<Response, AppError> {
    let same_origin = SameOrigin::from_headers(&headers);
    // The OAuth handshake and the bookkeeping actions need no logged-in user.
    if let (Some(verifier), Some(token)) = (&request.oauth_verifier, &request.oauth_token) {
        return Ok(login_callback(&state, state.cookies(&headers), verifier, token).await);
    }
    let action = request.action.as_deref().unwrap_or_default();
    if action == "logout" {
        return Ok((
            SESSION.without_tokens(state.cookies(&headers)),
            Redirect::to("/"),
        )
            .into_response());
    }
    if action == "authorize" {
        let Some(oauth) = state.oauth.as_ref() else {
            return Ok(api_response("OAuth is not configured"));
        };
        let (request_token, url) = oauth.initiate(&state.config.oauth_callback()).await?;
        let jar = SESSION.with_request_token(state.cookies(&headers), &request_token);
        return Ok((jar, Redirect::to(&url)).into_response());
    }
    if action == "get_flickr_key" {
        return Ok(flickr::key(&state));
    }
    if action == "flickr_api" {
        return Ok(flickr::proxy(&state, &request.params, same_origin).await);
    }
    if action == "flickr_thumb" {
        return Ok(flickr::thumbnail(&state, &request.url, same_origin).await);
    }
    if action == "check_existing_commons_filenames" {
        return Ok(flickr::existing_filenames(&state, &request.filenames).await);
    }
    if action == "check_flickr_files_in_commons" {
        return Ok(flickr::files_in_commons(&state, &request.data).await);
    }

    let Some(oauth) = state.oauth.as_ref() else {
        return Ok(api_response("OAuth is not configured"));
    };
    let site = request.site.as_deref().unwrap_or("commons.wikimedia.org");
    let wiki = match wikimisc::wiki::Wiki::from_domain_prefix(site.trim().trim_end_matches(".org"))
    {
        Ok(wiki) => wiki,
        Err(error) if request.botmode() => return Ok(api_response(&error.to_string())),
        Err(error) => return Err(error.into()),
    };
    let user = user::User {
        oauth,
        token: SESSION.access_token(&state.cookies(&headers)),
        api_url: wiki.api_url(),
        state: &state,
    };

    let mut out = Map::from_iter([
        ("error".to_string(), json!("OK")),
        ("data".to_string(), json!([])),
    ]);
    let writes = ["setpagetext", "upload", "upload_from_url", "sdc"];
    let result: Result<(), String> = match action {
        "checkauth" | "get_rights" => user.check().await.map(|rights| {
            let key = if action == "checkauth" {
                "data"
            } else {
                "result"
            };
            out.insert(key.to_string(), rights);
        }),
        // Changes only from this site: other sites could otherwise act in the user's name.
        a if writes.contains(&a) && !same_origin.allows() => {
            Err("Requests must come from this site".to_string())
        }
        "setpagetext" => {
            user.edit_page(
                &request.page,
                &request.text,
                &request.summary,
                &request.basetimestamp,
            )
            .await
        }
        "upload" | "upload_from_url" => {
            let (result, response) = user.upload(&request).await;
            out.insert("res".to_string(), response.unwrap_or(Value::Null));
            result
        }
        "sdc" => {
            let params: Value = serde_json::from_str(&request.params).unwrap_or(Value::Null);
            out.insert(
                "jle".to_string(),
                json!(if params.is_null() { 4 } else { 0 }),
            );
            out.insert("j".to_string(), params.clone());
            user.generic_action(params).await
        }
        _ if request.botmode() => Err("Unknown action".to_string()),
        _ => Ok(()),
    };

    if request.botmode() {
        if let Err(error) = result {
            out.insert("error".to_string(), error.into());
        }
        return Ok(jsonp(Value::Object(out), request.callback).into_response());
    }
    if let Err(error) = result {
        return Ok(api_response(&error));
    }
    Ok(api_response("OK"))
}

async fn login_callback(
    state: &AppState,
    jar: PrivateCookieJar,
    verifier: &str,
    token: &str,
) -> Response {
    let Some(oauth) = state.oauth.as_ref() else {
        return api_response("OAuth is not configured");
    };
    let Some(request) = SESSION.request_token(&jar).filter(|t| t.key == token) else {
        return Redirect::to("/").into_response();
    };
    match oauth.access_token(&request, verifier).await {
        Ok(access) => (SESSION.with_access_token(jar, &access), Redirect::to("/")).into_response(),
        Err(e) => {
            tracing::warn!("OAuth login failed: {e:#}");
            (
                StatusCode::BAD_GATEWAY,
                "The login failed; please try again.",
            )
                .into_response()
        }
    }
}

fn flag(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != "0")
}

fn is_valid_tag(tag: &str) -> bool {
    let mut bytes = tag.bytes();
    tag.len() <= 64
        && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn api_response(message: &str) -> Response {
    jsonp(json!({"error": message, "data": []}), None).into_response()
}

/// From `blockwarnings`: absent, empty, `0` or `false` blocks nothing; `1` or
/// `true` the defaults; otherwise a `|`- or `,`-separated list of warning keys.
fn blocking_warnings(raw: Option<&str>) -> Vec<String> {
    let raw = raw.unwrap_or_default().trim();
    match raw.to_lowercase().as_str() {
        "" | "0" | "false" => vec![],
        "1" | "true" => DEFAULT_BLOCKING_WARNINGS
            .iter()
            .map(|w| (*w).to_string())
            .collect(),
        _ => {
            let mut keys: Vec<String> = raw
                .split(['|', ','])
                .map(str::trim)
                .filter(|k| {
                    !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                })
                .map(str::to_string)
                .collect();
            keys.dedup();
            keys
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::web::test_support::{TestResponse, get, send_with};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;

    fn oauth_config() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let ini = dir.path().join("oauth.ini");
        std::fs::write(
            &ini,
            "[settings]\nagent = 'Test'\nconsumerKey = \"key\"\nconsumerSecret = secret\n",
        )
        .unwrap();
        let config = serde_json::from_value(json!({
            "oauth": ini,
            "replica_credentials": dir.path().join("none.cnf"),
        }))
        .unwrap();
        (dir, config)
    }

    fn key_config() -> (tempfile::TempDir, Config) {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("flickr.key");
        std::fs::write(&key, "ABC").unwrap();
        let config = serde_json::from_value(json!({
            "oauth": dir.path().join("none.ini"),
            "replica_credentials": dir.path().join("none.cnf"),
            "flickr_key_file": key,
        }))
        .unwrap();
        (dir, config)
    }

    async fn call(
        config: &Config,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> TestResponse {
        let mut builder = HttpRequest::builder().method(method).uri(uri);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        send_with(builder.body(Body::empty()).unwrap(), config.clone()).await
    }

    #[test]
    fn request_fields_default_to_empty() {
        let request: Request = serde_json::from_str("{}").unwrap();
        assert!(request.action.is_none());
        assert!(request.page.is_empty());
        assert!(request.tags.is_empty());
    }

    #[tokio::test]
    async fn oauthless_actions_answer_without_a_login() {
        let response = get("/api.php?action=authorize").await;
        assert_eq!(response.status.as_u16(), 200);
        assert!(response.body.contains("OAuth is not configured"));

        let response = get("/api.php?action=logout").await;
        assert!(response.status.is_redirection());
        assert_eq!(response.headers["location"], "/");

        let response = get("/api.php?oauth_verifier=v&oauth_token=t").await;
        assert!(response.body.contains("OAuth is not configured"));
    }

    #[tokio::test]
    async fn oauthed_requests_reject_unknown_sites_and_actions() {
        let (_dir, config) = oauth_config();

        let response = call(
            &config,
            "GET",
            "/api.php?action=checkauth&site=evil.example&botmode=1",
            &[],
        )
        .await;
        assert_eq!(response.status.as_u16(), 200);
        assert!(response.body.contains("unknown wiki"), "{}", response.body);

        let response = call(
            &config,
            "GET",
            "/api.php?action=checkauth&site=evil.example",
            &[],
        )
        .await;
        assert_eq!(response.status.as_u16(), 400);

        let response = call(
            &config,
            "GET",
            "/api.php?action=nope&botmode=1&callback=cb",
            &[],
        )
        .await;
        assert!(response.body.starts_with("cb("), "{}", response.body);
        assert!(response.body.contains("Unknown action"));

        let response = call(&config, "GET", "/api.php?action=checkauth&botmode=1", &[]).await;
        assert!(response.body.contains("You have not authorised"));
    }

    #[tokio::test]
    async fn writes_require_same_origin_and_sdc_parses_params() {
        let (_dir, config) = oauth_config();

        let response = call(
            &config,
            "GET",
            "/api.php?action=setpagetext&page=P&text=T&botmode=1&callback=cb",
            &[],
        )
        .await;
        assert!(response.body.starts_with("cb("));
        assert!(response.body.contains("Requests must come from this site"));

        let response = call(
            &config,
            "GET",
            "/api.php?action=setpagetext&page=P&text=T&botmode=1",
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert!(response.body.contains("You have not authorised"));

        let response = call(
            &config,
            "GET",
            "/api.php?action=sdc&params=notjson&botmode=1",
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert!(response.body.contains("\"jle\":4"), "{}", response.body);
        assert!(response.body.contains("\"j\":null"));
        assert!(response.body.contains("You have not authorised"));

        let params = urlencoding::encode("{}");
        let response = call(
            &config,
            "GET",
            &format!("/api.php?action=sdc&params={params}&botmode=1"),
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert!(response.body.contains("\"jle\":0"), "{}", response.body);
    }

    #[tokio::test]
    async fn flickr_endpoints_validate_requests_without_calling_flickr() {
        let (_dir, config) = key_config();

        let response = call(&config, "GET", "/api.php?action=get_flickr_key", &[]).await;
        assert!(response.body.contains("\"status\":\"OK\""));
        assert!(response.body.contains("\"data\":\"ABC\""));

        let response = call(
            &config,
            "GET",
            "/api.php?action=flickr_api&params=%7B%7D",
            &[],
        )
        .await;
        assert!(response.body.contains("Requests must come from this site"));

        let response = call(
            &config,
            "GET",
            "/api.php?action=flickr_api&params=notjson",
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert!(response.body.contains("Invalid Flickr parameters"));

        let encoded = urlencoding::encode("{\"method\":\"flickr.test.echo\"}");
        let response = call(
            &config,
            "GET",
            &format!("/api.php?action=flickr_api&params={encoded}"),
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert!(response.body.contains("Unknown Flickr method"));

        let encoded = urlencoding::encode(r#"{"method":"flickr.photos.getInfo","photo_id":{}}"#);
        let response = call(
            &config,
            "GET",
            &format!("/api.php?action=flickr_api&params={encoded}"),
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert!(response.body.contains("Invalid Flickr parameter photo_id"));

        let url = urlencoding::encode("https://live.staticflickr.com/1.jpg");
        let response = call(
            &config,
            "GET",
            &format!("/api.php?action=flickr_thumb&url={url}"),
            &[],
        )
        .await;
        assert_eq!(response.status.as_u16(), 403);

        let url = urlencoding::encode("http://live.staticflickr.com/1.jpg");
        let response = call(
            &config,
            "GET",
            &format!("/api.php?action=flickr_thumb&url={url}"),
            &[("sec-fetch-site", "same-origin")],
        )
        .await;
        assert_eq!(response.status.as_u16(), 400);
    }

    #[tokio::test]
    async fn flickr_checks_handle_bad_input_without_replicas() {
        let response =
            get("/api.php?action=check_existing_commons_filenames&filenames=notjson").await;
        assert!(response.body.contains("Invalid filename list"));

        let response =
            get("/api.php?action=check_existing_commons_filenames&filenames=%5B%5D").await;
        assert!(
            response.body.contains("\"status\":\"OK\""),
            "{}",
            response.body
        );
        assert!(response.body.contains("\"files\":{}"));

        let response = get("/api.php?action=check_flickr_files_in_commons&data=notjson").await;
        assert!(response.body.contains("Invalid data"));

        let response = get("/api.php?action=check_flickr_files_in_commons&data=%7B%7D").await;
        assert!(
            response
                .body
                .contains("The Commons database is unavailable")
        );
    }

    #[test]
    fn warning_lists() {
        assert!(blocking_warnings(None).is_empty());
        assert!(blocking_warnings(Some("0")).is_empty());
        assert_eq!(
            blocking_warnings(Some("1")),
            ["duplicate", "duplicate-archive"]
        );
        assert_eq!(
            blocking_warnings(Some("exists|duplicate")),
            ["exists", "duplicate"]
        );
        assert!(blocking_warnings(Some("bad key!")).is_empty());
    }

    #[test]
    fn change_tags_are_validated_and_deduplicated() {
        let request = Request {
            tags: "flickr2commons|flickr2commons|ok_tag|bad tag|-bad|".into(),
            ..Default::default()
        };
        assert_eq!(request.change_tags(), ["flickr2commons", "ok_tag"]);
        assert!(Request::default().change_tags().is_empty());
    }
}
