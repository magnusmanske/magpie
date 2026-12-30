//! The logged-in user, acting on one wiki: checks, edits, and uploads.

use super::{NOT_AUTHORIZED, Request};
use crate::state::AppState;
use mediawiki_upload::{Credentials, FileName, UploadError, UploadRequest, Uploader};
use serde_json::{Value, json};
use std::time::Duration;
use wikimisc::oauth1::{OAuth, Token};

/// A pause after each edit or upload, as the old tools made.
const EDIT_DELAY: Duration = Duration::from_secs(1);

pub(super) struct User<'a> {
    pub(super) oauth: &'a OAuth,
    pub(super) token: Option<Token>,
    pub(super) api_url: String,
    pub(super) state: &'a AppState,
}

impl User<'_> {
    async fn api(&self, params: &[(&str, &str)]) -> Result<Value, String> {
        let token = self
            .token
            .as_ref()
            .ok_or_else(|| NOT_AUTHORIZED.to_string())?;
        self.oauth
            .api(&self.api_url, Some(token), params)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    /// The user's rights, if they may use this tool: logged in and autoconfirmed.
    pub async fn check(&self) -> Result<Value, String> {
        let rights = self
            .api(&[
                ("action", "query"),
                ("meta", "userinfo"),
                ("uiprop", "blockinfo|groups|rights"),
            ])
            .await?;
        if rights["error"]["code"] == "mwoauth-invalid-authorization" || rights["error"].is_string()
        {
            return Err(NOT_AUTHORIZED.to_string());
        }
        let userinfo = &rights["query"]["userinfo"];
        if userinfo.is_null() || userinfo.get("anon").is_some() {
            return Err("Auth not OK: not logged in".to_string());
        }
        let groups = userinfo["groups"].as_array().into_iter().flatten();
        if !groups
            .filter_map(Value::as_str)
            .any(|g| g == "autoconfirmed")
        {
            return Err("Auth not OK: your account needs to be autoconfirmed".to_string());
        }
        Ok(rights)
    }

    async fn csrf_token(&self) -> Result<String, String> {
        let answer = self.api(&[("action", "query"), ("meta", "tokens")]).await?;
        answer["query"]["tokens"]["csrftoken"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("Bad API response: {answer}"))
    }

    pub async fn edit_page(
        &self,
        page: &str,
        text: &str,
        summary: &str,
        basetimestamp: &str,
    ) -> Result<(), String> {
        self.check().await?;
        let text = text.trim();
        if text.is_empty() {
            return Err("No text given".to_string());
        }
        let token = self.csrf_token().await?;
        let summary = summary.trim();
        let basetimestamp = basetimestamp.trim();
        let mut params = vec![
            ("action", "edit"),
            ("title", page.trim()),
            ("text", text),
            ("summary", summary),
            ("minor", ""),
            ("token", token.as_str()),
        ];
        if !basetimestamp.is_empty() {
            params.push(("basetimestamp", basetimestamp));
        }
        let answer = self.api(&params).await?;
        if let Some(error) = api_error(&answer) {
            return Err(error);
        }
        tokio::time::sleep(EDIT_DELAY).await;
        Ok(())
    }

    /// Any API action given as JSON, e.g. `wbeditentity` for structured data.
    pub async fn generic_action(&self, params: Value) -> Result<(), String> {
        self.check().await?;
        let Value::Object(params) = params else {
            return Err("params must be a JSON object".to_string());
        };
        if !params.contains_key("action") {
            return Err(format!("No action in {}", Value::Object(params)));
        }
        let token = self.csrf_token().await?;
        let mut fields: Vec<(String, String)> = params
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    if let Value::String(s) = v {
                        s
                    } else {
                        v.to_string()
                    },
                )
            })
            .collect();
        fields.extend([
            ("token".to_string(), token),
            ("bot".to_string(), "1".to_string()),
        ]);
        let fields: Vec<(&str, &str)> = fields
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let answer = self.api(&fields).await?;
        if let Some(error) = api_error(&answer) {
            return Err(error);
        }
        tokio::time::sleep(EDIT_DELAY).await;
        Ok(())
    }

    /// Downloads the file from the request's URL and uploads it. Also returns
    /// the API's last answer, which callers read (`res.upload.warnings`).
    pub async fn upload(&self, request: &Request) -> (Result<(), String>, Option<Value>) {
        match self.try_upload(request).await {
            Ok(answer) => (Ok(()), answer),
            Err((error, answer)) => (Err(error), answer),
        }
    }

    async fn try_upload(
        &self,
        request: &Request,
    ) -> Result<Option<Value>, (String, Option<Value>)> {
        self.check().await.map_err(|e| (e, None))?;
        let token = self
            .token
            .as_ref()
            .ok_or_else(|| (NOT_AUTHORIZED.to_string(), None))?;
        let url = request.url.trim();
        if url.is_empty() {
            return Err(("No URL given".to_string(), None));
        }
        let name = match request.newfile.trim() {
            "" => FileName::from_url(url),
            name => FileName::new(name),
        }
        .map_err(|e| (format!("Invalid file name: {e}"), None))?;

        let (file, _size) = crate::download::download(
            &self.state.download,
            url,
            self.state.config.max_upload_bytes,
        )
        .await
        .map_err(|e| {
            (
                format!("Could not download the source URL: {e:#} ({url})"),
                None,
            )
        })?;

        let mut upload_request = UploadRequest::new(name)
            .text(request.desc.trim())
            .comment(request.comment.trim())
            .blocking_warnings(request.blocking_warnings())
            .tags(request.change_tags())
            .chunk_size(self.state.config.chunk_size);
        if request.ignore_warnings() {
            upload_request = upload_request.ignore_warnings();
        }
        let uploader = Uploader::new(
            &self.api_url,
            crate::state::USER_AGENT,
            Credentials::oauth1(
                self.oauth.consumer().key(),
                self.oauth.consumer().secret(),
                token.key.clone(),
                token.secret.clone(),
            ),
        )
        .map_err(|e| (format!("Cannot set up the upload: {e}"), None))?;

        match uploader.upload_file(file.path(), upload_request).await {
            Ok(success) => {
                tokio::time::sleep(EDIT_DELAY).await;
                let answer = json!({"upload": {
                    "result": "Success",
                    "filename": success.filename,
                    "warnings": success.warnings,
                }});
                Ok(Some(answer))
            }
            Err(UploadError::Upload(failure)) => {
                let answer = json!({"upload": {
                    "result": failure.result,
                    "warnings": failure.warnings,
                    "filekey": failure.file_key,
                }});
                Err((failure.to_string(), Some(answer)))
            }
            Err(error) => Err((format!("{error}"), None)),
        }
    }
}

fn api_error(answer: &Value) -> Option<String> {
    let error = &answer["error"];
    if error.is_null() {
        return None;
    }
    let info = error["info"]
        .as_str()
        .or_else(|| error["code"].as_str())
        .or_else(|| error.as_str());
    Some(info.unwrap_or("unknown API error").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use axum::extract::Form;
    use axum::routing::post;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use wikimisc::oauth1::Consumer;

    type Sent = Arc<Mutex<Vec<HashMap<String, String>>>>;

    async fn mock_api<F>(answer: F) -> (String, Sent)
    where
        F: Fn(&HashMap<String, String>) -> Value + Send + Sync + 'static,
    {
        let sent: Sent = Arc::new(Mutex::new(Vec::new()));
        let recorded = sent.clone();
        let answer = Arc::new(answer);
        let app = axum::Router::new().route(
            "/api",
            post(move |Form(form): Form<HashMap<String, String>>| {
                let recorded = recorded.clone();
                let answer = answer.clone();
                async move {
                    let response = answer(&form);
                    recorded.lock().unwrap().push(form);
                    Json(response)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}/api"), sent)
    }

    fn app_state() -> AppState {
        AppState::new(serde_json::from_str("{}").unwrap()).unwrap()
    }

    fn oauth() -> OAuth {
        OAuth::new(
            Consumer::new("key", "secret", "agent"),
            reqwest::Client::new(),
        )
    }

    fn token() -> Token {
        Token {
            key: "tok".into(),
            secret: "sec".into(),
        }
    }

    fn autoconfirmed(form: &HashMap<String, String>) -> bool {
        form.get("action").map(String::as_str) == Some("query")
            && form.get("meta").map(String::as_str) == Some("userinfo")
    }

    #[test]
    fn api_errors_become_messages() {
        assert_eq!(api_error(&json!({})), None);
        assert_eq!(
            api_error(&json!({"error": {"code": "badtoken"}})).as_deref(),
            Some("badtoken")
        );
        assert_eq!(
            api_error(&json!({"error": {"code": "x", "info": "Bad token"}})).as_deref(),
            Some("Bad token")
        );
        assert_eq!(
            api_error(&json!({"error": "plain"})).as_deref(),
            Some("plain")
        );
    }

    #[tokio::test]
    async fn check_requires_a_token() {
        let state = app_state();
        let oauth = oauth();
        let user = User {
            oauth: &oauth,
            token: None,
            api_url: "http://127.0.0.1:1/api".into(),
            state: &state,
        };
        assert_eq!(user.check().await.unwrap_err(), NOT_AUTHORIZED);
        assert_eq!(
            user.edit_page("P", "T", "", "").await.unwrap_err(),
            NOT_AUTHORIZED
        );
        assert_eq!(
            user.generic_action(json!({"action": "x"}))
                .await
                .unwrap_err(),
            NOT_AUTHORIZED
        );
    }

    #[tokio::test]
    async fn check_accepts_only_autoconfirmed_users() {
        let cases = [
            (
                json!({"query": {"userinfo": {"groups": ["autoconfirmed", "user"]}}}),
                None,
            ),
            (
                json!({"query": {"userinfo": {"anon": true, "groups": []}}}),
                Some("not logged in"),
            ),
            (json!({"query": {}}), Some("not logged in")),
            (
                json!({"query": {"userinfo": {"groups": ["user"]}}}),
                Some("autoconfirmed"),
            ),
            (json!({"error": "bad"}), Some("You have not authorised")),
            (
                json!({"error": {"code": "mwoauth-invalid-authorization"}}),
                Some("You have not authorised"),
            ),
            (json!({"error": {"code": "other"}}), Some("not logged in")),
        ];
        for (answer, expected) in cases {
            let answer = answer.clone();
            let (api_url, _) = mock_api(move |_| answer.clone()).await;
            let state = app_state();
            let oauth = oauth();
            let user = User {
                oauth: &oauth,
                token: Some(token()),
                api_url,
                state: &state,
            };
            let result = user.check().await;
            match expected {
                None => assert!(result.is_ok()),
                Some(needle) => {
                    let error = result.unwrap_err();
                    assert!(error.contains(needle), "{error}");
                }
            }
        }
    }

    #[tokio::test]
    async fn edit_page_sends_a_tokenised_edit() {
        let (api_url, sent) = mock_api(|form| {
            if autoconfirmed(form) {
                json!({"query": {"userinfo": {"groups": ["autoconfirmed"]}}})
            } else if form.get("action").map(String::as_str) == Some("query") {
                json!({"query": {"tokens": {"csrftoken": "TOKEN+\""}}})
            } else {
                json!({"edit": {"result": "Success"}})
            }
        })
        .await;
        let state = app_state();
        let oauth = oauth();
        let user = User {
            oauth: &oauth,
            token: Some(token()),
            api_url,
            state: &state,
        };
        user.edit_page(" Page ", " text ", " summary ", "2020-01-01T00:00:00Z")
            .await
            .unwrap();
        let requests = sent.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let edit = &requests[2];
        assert_eq!(edit["action"], "edit");
        assert_eq!(edit["title"], "Page");
        assert_eq!(edit["text"], "text");
        assert_eq!(edit["summary"], "summary");
        assert_eq!(edit["minor"], "");
        assert_eq!(edit["token"], "TOKEN+\"");
        assert_eq!(edit["basetimestamp"], "2020-01-01T00:00:00Z");
        assert_eq!(edit["format"], "json");
    }

    #[tokio::test]
    async fn edit_errors_and_empty_text_are_reported() {
        let (api_url, sent) = mock_api(|form| {
            if autoconfirmed(form) {
                json!({"query": {"userinfo": {"groups": ["autoconfirmed"]}}})
            } else if form.get("action").map(String::as_str) == Some("query") {
                json!({"query": {"tokens": {"csrftoken": "TOKEN"}}})
            } else {
                json!({"error": {"code": "protectedpage", "info": "Protected"}})
            }
        })
        .await;
        let state = app_state();
        let oauth = oauth();
        let user = User {
            oauth: &oauth,
            token: Some(token()),
            api_url,
            state: &state,
        };
        let error = user.edit_page("P", "   ", "", "").await.unwrap_err();
        assert_eq!(error, "No text given");
        assert_eq!(sent.lock().unwrap().len(), 1);

        let error = user.edit_page("P", "T", "", "").await.unwrap_err();
        assert_eq!(error, "Protected");
        let requests = sent.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(!requests[3].contains_key("basetimestamp"));
    }

    #[tokio::test]
    async fn generic_action_validates_and_sends_actions() {
        let (api_url, sent) = mock_api(|form| {
            if autoconfirmed(form) {
                json!({"query": {"userinfo": {"groups": ["autoconfirmed"]}}})
            } else if form.get("action").map(String::as_str) == Some("query") {
                json!({"query": {"tokens": {"csrftoken": "TOKEN"}}})
            } else if form.get("action").map(String::as_str) == Some("badedit") {
                json!({"error": {"info": "Bad token"}})
            } else {
                json!({"entity": {}})
            }
        })
        .await;
        let state = app_state();
        let oauth = oauth();
        let user = User {
            oauth: &oauth,
            token: Some(token()),
            api_url,
            state: &state,
        };
        assert_eq!(
            user.generic_action(json!("nope")).await.unwrap_err(),
            "params must be a JSON object"
        );
        let error = user
            .generic_action(json!({"meta": "info"}))
            .await
            .unwrap_err();
        assert!(error.starts_with("No action in"), "{error}");

        user.generic_action(json!({"action": "wbeditentity", "id": "Q1", "data": {"x": 1}}))
            .await
            .unwrap();
        {
            let requests = sent.lock().unwrap();
            assert_eq!(requests.len(), 5);
            let last = &requests[4];
            assert_eq!(last["action"], "wbeditentity");
            assert_eq!(last["id"], "Q1");
            assert_eq!(last["data"], "{\"x\":1}");
            assert_eq!(last["bot"], "1");
            assert_eq!(last["token"], "TOKEN");
        }

        let error = user
            .generic_action(json!({"action": "badedit"}))
            .await
            .unwrap_err();
        assert_eq!(error, "Bad token");
    }

    #[tokio::test]
    async fn upload_reports_early_errors() {
        let (api_url, _) = mock_api(|form| {
            if autoconfirmed(form) {
                json!({"query": {"userinfo": {"groups": ["autoconfirmed"]}}})
            } else {
                json!({"query": {"tokens": {"csrftoken": "TOKEN"}}})
            }
        })
        .await;
        let state = app_state();
        let oauth = oauth();
        let user = User {
            oauth: &oauth,
            token: Some(token()),
            api_url,
            state: &state,
        };

        let request = Request {
            url: "   ".into(),
            ..Default::default()
        };
        let (result, answer) = user.upload(&request).await;
        assert_eq!(result.unwrap_err(), "No URL given");
        assert!(answer.is_none());

        let request = Request {
            url: "https://example.org/a.jpg".into(),
            newfile: "bad|name".into(),
            ..Default::default()
        };
        let (result, _) = user.upload(&request).await;
        assert!(result.unwrap_err().starts_with("Invalid file name:"));

        let request = Request {
            url: "http://127.0.0.1/a.jpg".into(),
            ..Default::default()
        };
        let (result, answer) = user.upload(&request).await;
        assert!(
            result
                .unwrap_err()
                .starts_with("Could not download the source URL:")
        );
        assert!(answer.is_none());
    }
}
