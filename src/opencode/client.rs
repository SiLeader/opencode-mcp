use std::time::Duration;

use reqwest::{Method, RequestBuilder, StatusCode, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use super::dto::*;
use crate::{
    config::OPENCODE_VERSION,
    error::{Error, Result},
};

const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const HISTORY_PAGE: &str = "20";
const MAX_HISTORY_PAGES: usize = 500;
/// Operations used by this client; a newer OpenCode release must still provide them.
const REQUIRED_OPERATIONS: [(&str, &str); 12] = [
    ("/api/location", "get"),
    ("/api/model", "get"),
    ("/api/session", "post"),
    ("/api/session/{sessionID}", "get"),
    ("/api/session/{sessionID}/prompt", "post"),
    ("/api/session/{sessionID}/inbox", "get"),
    ("/api/session/{sessionID}/message", "get"),
    ("/api/session/{sessionID}/message/{messageID}", "get"),
    ("/api/session/{sessionID}/interrupt", "post"),
    ("/api/session/{sessionID}/permission", "get"),
    ("/api/session/{sessionID}/form", "get"),
    ("/api/experimental/session/{sessionID}/wait", "post"),
];
const MODEL_LOADING: Duration = Duration::from_secs(10);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq, Eq)]
pub enum Completion {
    Succeeded {
        summary: String,
        unresolved: Vec<&'static str>,
        tokens: Option<TokenCounts>,
    },
    Failed,
    Interrupted,
}

pub struct Client {
    client: reqwest::Client,
    base: Url,
    password: SecretString,
}

pub struct Submission {
    id: String,
    previous_idle: Option<f64>,
}

impl Client {
    pub fn new(base: Url, password: SecretString) -> Result<Self> {
        if password.expose_secret().is_empty() {
            return Err(Error::invalid("OpenCode credential is empty"));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| Error::internal())?;
        Ok(Self {
            client,
            base,
            password,
        })
    }

    fn request(&self, method: Method, segments: &[&str]) -> Result<RequestBuilder> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| Error::internal())?
            .clear()
            .push("api")
            .extend(segments);
        Ok(self
            .client
            .request(method, url)
            .timeout(RESPONSE_TIMEOUT)
            .basic_auth("opencode", Some(self.password.expose_secret()))
            .header(reqwest::header::ACCEPT, "application/json"))
    }

    async fn send(request: RequestBuilder, expected: StatusCode) -> Result<reqwest::Response> {
        let response = request.send().await.map_err(|error| {
            let mut failure = Error::new("OPENCODE_UNAVAILABLE", "OpenCode request failed");
            failure.retryable = error.is_timeout() || error.is_connect();
            failure
        })?;
        let status = response.status();
        if status == expected {
            return Ok(response);
        }
        Err(match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                Error::new("PERMISSION_DENIED", "OpenCode authorization failed")
            }
            StatusCode::NOT_FOUND => {
                Error::new("OPENCODE_NOT_FOUND", "OpenCode resource was not found")
            }
            StatusCode::CONFLICT => {
                Error::new("CONFLICT", "OpenCode reported an identifier conflict")
            }
            StatusCode::BAD_REQUEST => {
                Error::new("API_INCOMPATIBLE", "OpenCode rejected the request contract")
            }
            status if status.is_server_error() => {
                let mut failure =
                    Error::new("OPENCODE_UNAVAILABLE", "OpenCode reported a server error");
                failure.retryable = true;
                failure
            }
            _ => Error::new("API_INCOMPATIBLE", "OpenCode returned an unexpected status"),
        })
    }

    async fn json<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
        let mut response = Self::send(request, StatusCode::OK).await?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            let mut failure =
                Error::new("OPENCODE_UNAVAILABLE", "OpenCode response was interrupted");
            failure.retryable = true;
            failure
        })? {
            if chunk.len() > MAX_RESPONSE - body.len() {
                return Err(Error::new(
                    "API_INCOMPATIBLE",
                    "OpenCode response exceeds the size limit",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body)
            .map_err(|_| Error::new("API_INCOMPATIBLE", "Unexpected OpenCode response"))
    }

    async fn get<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T> {
        for attempt in 0_u32.. {
            let request = self.request(Method::GET, segments)?.query(query);
            match Self::json(request).await {
                Err(error) if error.retryable && attempt < 2 => {
                    let jitter = u64::from(Uuid::new_v4().as_bytes()[0]) % 75;
                    sleep(Duration::from_millis(100 * 2_u64.pow(attempt) + jitter)).await;
                }
                result => return result,
            }
        }
        unreachable!()
    }

    pub async fn version(&self) -> Result<String> {
        let info: ServerInfo = self.get(&["info"], &[]).await?;
        Ok(info.version)
    }

    pub async fn check_version(&self) -> Result<()> {
        if self.version().await? != OPENCODE_VERSION {
            return Err(Error::new(
                "API_INCOMPATIBLE",
                "OpenCode must be version 2.5.0",
            ));
        }
        Ok(())
    }

    /// Accepts any OpenCode release that still provides the V2 operations used here.
    pub async fn check_operations(&self) -> Result<()> {
        let live = self.openapi().await?;
        if REQUIRED_OPERATIONS
            .iter()
            .any(|(path, method)| live["paths"][path][method].is_null())
        {
            return Err(Error::new(
                "API_INCOMPATIBLE",
                "This OpenCode release lacks a required V2 API operation",
            ));
        }
        Ok(())
    }

    async fn openapi(&self) -> Result<serde_json::Value> {
        let endpoint = self
            .base
            .join("/openapi.json")
            .map_err(|_| Error::internal())?;
        let request = self
            .client
            .get(endpoint)
            .timeout(RESPONSE_TIMEOUT)
            .basic_auth("opencode", Some(self.password.expose_secret()));
        Self::json(request).await
    }

    pub async fn check_contract(&self) -> Result<()> {
        self.check_version().await?;
        let live = self.openapi().await?;
        let pinned: serde_json::Value =
            serde_json::from_str(include_str!("../../schemas/opencode-v2.json"))
                .map_err(|_| Error::internal())?;
        if live != pinned {
            return Err(Error::new(
                "API_INCOMPATIBLE",
                "OpenCode schema differs from the pinned contract",
            ));
        }
        Ok(())
    }

    pub async fn check_location(&self, directory: &str) -> Result<()> {
        let location: Location = self
            .get(&["location"], &[("location[directory]", directory)])
            .await?;
        if location.directory != directory {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "OpenCode resolved an unexpected work directory",
            ));
        }
        Ok(())
    }

    pub async fn check_model(&self, directory: &str, model: &ModelRef) -> Result<()> {
        // A location's models load in the background after its first request.
        let deadline = Instant::now() + MODEL_LOADING;
        loop {
            let available: Envelope<Vec<ModelInfo>> = self
                .get(&["model"], &[("location[directory]", directory)])
                .await?;
            if available.data.iter().any(|item| {
                item.enabled && item.provider_id == model.provider_id && item.id == model.id
            }) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(Error::new(
                    "MODEL_UNAVAILABLE",
                    "Selected model is unavailable in OpenCode",
                ));
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    async fn session(&self, id: &str) -> Result<Session> {
        let result: Envelope<Session> = self.get(&["session", id], &[]).await?;
        Ok(result.data)
    }

    fn verify_session(spec: &SessionSpec, session: &Session) -> Result<()> {
        if session.id != spec.id
            || session.location.directory != spec.directory
            || session.model.as_ref() != Some(&spec.model)
            || session.agent.as_ref() != Some(&spec.agent)
        {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "OpenCode session identity does not match",
            ));
        }
        Ok(())
    }

    pub async fn create(&self, spec: &SessionSpec) -> Result<()> {
        let body = CreateSession {
            id: &spec.id,
            title: &spec.title,
            location: Location {
                directory: spec.directory.clone(),
            },
            agent: &spec.agent,
            model: &spec.model,
            permissions: &spec.permissions,
        };
        let request = self.request(Method::POST, &["session"])?.json(&body);
        let session = match Self::json::<Envelope<Session>>(request).await {
            Ok(result) => result.data,
            Err(error) if error.retryable => self.session(&spec.id).await?,
            Err(error) => return Err(error),
        };
        Self::verify_session(spec, &session)
    }

    pub async fn submit(&self, spec: &SessionSpec, id: &str, text: &str) -> Result<Submission> {
        let session = self.session(&spec.id).await?;
        Self::verify_session(spec, &session)?;
        let submission = Submission {
            id: id.to_owned(),
            previous_idle: session.time.idle,
        };
        let request = self
            .request(Method::POST, &["session", &spec.id, "prompt"])?
            .json(&Prompt { id, text });
        match Self::json::<Envelope<Identified>>(request).await {
            Ok(result) if result.data.id == id => Ok(submission),
            Ok(_) => Err(Error::new(
                "API_INCOMPATIBLE",
                "OpenCode acknowledged a different message",
            )),
            Err(error) if error.retryable => {
                let queued: Envelope<Vec<Identified>> =
                    self.get(&["session", &spec.id, "inbox"], &[]).await?;
                if queued.data.iter().any(|item| item.id == id) {
                    return Ok(submission);
                }
                let delivered: Envelope<Message> =
                    self.get(&["session", &spec.id, "message", id], &[]).await?;
                if delivered.data.id != id || !matches!(delivered.data.kind, MessageKind::User) {
                    return Err(Error::new(
                        "API_INCOMPATIBLE",
                        "OpenCode returned an unexpected message",
                    ));
                }
                Ok(submission)
            }
            Err(error) => Err(error),
        }
    }

    async fn reject_interactions(&self, session: &str) -> Result<bool> {
        let permissions: Envelope<Vec<Identified>> =
            self.get(&["session", session, "permission"], &[]).await?;
        for request in permissions.data {
            let reply = self
                .request(
                    Method::POST,
                    &["session", session, "permission", &request.id, "reply"],
                )?
                .json(&serde_json::json!({ "decision": "reject" }));
            Self::send(reply, StatusCode::NO_CONTENT).await?;
        }
        let forms: Envelope<Vec<Identified>> = self.get(&["session", session, "form"], &[]).await?;
        let has_forms = !forms.data.is_empty();
        for form in forms.data {
            let cancel = self.request(Method::DELETE, &["session", session, "form", &form.id])?;
            Self::send(cancel, StatusCode::NO_CONTENT).await?;
        }
        Ok(has_forms)
    }

    pub async fn resume(&self, spec: &SessionSpec, id: &str) -> Result<Submission> {
        Self::verify_session(spec, &self.session(&spec.id).await?)?;
        let delivered: Envelope<Message> =
            self.get(&["session", &spec.id, "message", id], &[]).await?;
        if delivered.data.id != id
            || !matches!(delivered.data.kind, MessageKind::User)
            || delivered.data.time.is_none()
        {
            return Err(Error::new(
                "API_INCOMPATIBLE",
                "OpenCode delivery could not be matched",
            ));
        }
        // Wait also correlates the terminal outcome to this delivery and a child assistant.
        Ok(Submission {
            id: id.to_owned(),
            previous_idle: None,
        })
    }

    pub async fn wait(&self, spec: &SessionSpec, submission: &Submission) -> Result<Completion> {
        let mut forms = false;
        loop {
            forms |= self.reject_interactions(&spec.id).await?;
            let user: Envelope<Message> = match self
                .get(&["session", &spec.id, "message", &submission.id], &[])
                .await
            {
                Ok(user) => user,
                Err(error) if error.code == "OPENCODE_NOT_FOUND" => {
                    sleep(Duration::from_millis(200)).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if user.data.id != submission.id || !matches!(user.data.kind, MessageKind::User) {
                return Err(Error::new(
                    "API_INCOMPATIBLE",
                    "OpenCode returned an unexpected message",
                ));
            }
            let created = user
                .data
                .time
                .ok_or_else(|| {
                    Error::new("API_INCOMPATIBLE", "OpenCode message timestamp is missing")
                })?
                .created;
            let request = self
                .request(Method::POST, &["experimental", "session", &spec.id, "wait"])?
                .timeout(Duration::from_secs(2));
            match Self::send(request, StatusCode::NO_CONTENT).await {
                Ok(_) => {
                    let status = self.session(&spec.id).await?;
                    Self::verify_session(spec, &status)?;
                    let Some(outcome) = Self::new_outcome(&status, submission, created) else {
                        sleep(Duration::from_millis(200)).await;
                        continue;
                    };
                    let history = self.history(&spec.id, &submission.id).await?;
                    if let Some(outcome) =
                        Self::complete(spec, &submission.id, &history, outcome, forms)?
                    {
                        return Ok(outcome);
                    }
                }
                Err(error) if error.retryable => {}
                Err(error) => return Err(error),
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    /// Reads messages, newest first, back to the submitted prompt.
    async fn history(&self, session: &str, message: &str) -> Result<Vec<Message>> {
        let segments = ["session", session, "message"];
        let mut page: MessagePage = self
            .get(&segments, &[("order", "desc"), ("limit", HISTORY_PAGE)])
            .await?;
        let mut history = Vec::new();
        for _ in 0..MAX_HISTORY_PAGES {
            let found = page.data.iter().any(|item| item.id == message);
            history.append(&mut page.data);
            let Some(next) = page.cursor.next.filter(|_| !found) else {
                return Ok(history);
            };
            page = self
                .get(&segments, &[("cursor", &next), ("limit", HISTORY_PAGE)])
                .await?;
        }
        Err(Error::new(
            "API_INCOMPATIBLE",
            "OpenCode message history did not reach the submitted prompt",
        ))
    }

    fn new_outcome(status: &Session, submission: &Submission, created: f64) -> Option<Outcome> {
        let idle = status.time.idle?;
        if idle < created
            || submission
                .previous_idle
                .is_some_and(|previous| idle <= previous)
        {
            return None;
        }
        status.outcome
    }

    fn complete(
        spec: &SessionSpec,
        message: &str,
        history: &[Message],
        outcome: Outcome,
        forms: bool,
    ) -> Result<Option<Completion>> {
        let Some(index) = history
            .iter()
            .position(|item| item.id == message && matches!(item.kind, MessageKind::User))
        else {
            return Ok(None);
        };
        let attempt = &history[..index];
        let mut newest_text = None;
        let mut assistant_found = false;
        let mut usage = Some(TokenCounts::default());
        for item in attempt {
            match &item.kind {
                MessageKind::Assistant {
                    agent,
                    model,
                    content,
                    tokens,
                } => {
                    assistant_found = true;
                    if model != &spec.model || agent != &spec.agent {
                        return Err(Error::new(
                            "MODEL_NOT_ALLOWED",
                            "OpenCode ran another model or agent",
                        ));
                    }
                    if newest_text.is_none() {
                        newest_text = content
                            .iter()
                            .filter_map(|part| match part {
                                Part::Text { text } => Some(text.as_str()),
                                Part::Other => None,
                            })
                            .next();
                    }
                    usage = usage.and_then(|total| {
                        let tokens = (*tokens)?;
                        Some(TokenCounts {
                            input: total.input.checked_add(tokens.input)?,
                            output: total.output.checked_add(tokens.output)?,
                        })
                    });
                }
                MessageKind::User => {
                    return Err(Error::new(
                        "CONFLICT",
                        "Another prompt ran in the OpenCode session",
                    ));
                }
                MessageKind::Other => {}
            }
        }
        let mut unresolved = Vec::new();
        if forms {
            unresolved.push("OpenCode requested user input");
        }
        if outcome == Outcome::Succeeded && !assistant_found {
            return Ok(None);
        }
        Ok(Some(match outcome {
            Outcome::Succeeded => Completion::Succeeded {
                summary: newest_text.unwrap_or_default().to_owned(),
                unresolved,
                tokens: usage,
            },
            Outcome::Failed => Completion::Failed,
            Outcome::Interrupted => Completion::Interrupted,
        }))
    }

    pub async fn interrupt(&self, session: &str) -> Result<bool> {
        let request = self
            .request(Method::POST, &["session", session, "interrupt"])?
            .query(&[("resume", "false")]);
        let action: Interrupt = Self::json(request).await?;
        if !action.interrupted {
            return Ok(false);
        }
        let wait = self.request(Method::POST, &["experimental", "session", session, "wait"])?;
        Self::send(wait, StatusCode::NO_CONTENT).await?;
        let status = self.session(session).await?;
        Ok(status.outcome == Some(Outcome::Interrupted))
    }
}

impl Client {
    pub async fn models(&self) -> Result<Vec<ModelRef>> {
        let deadline = Instant::now() + MODEL_LOADING;
        let mut response: Envelope<Vec<ModelInfo>> = self.get(&["model"], &[]).await?;
        while response.data.is_empty() && Instant::now() < deadline {
            sleep(Duration::from_millis(200)).await;
            response = self.get(&["model"], &[]).await?;
        }
        Ok(response
            .data
            .into_iter()
            .filter(|model| model.enabled)
            .map(|model| ModelRef {
                id: model.id,
                provider_id: model.provider_id,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> SessionSpec {
        SessionSpec {
            id: "ses_example".into(),
            title: "test".into(),
            directory: "/work".into(),
            agent: "worker".into(),
            model: ModelRef {
                id: "coder".into(),
                provider_id: "local".into(),
            },
            permissions: vec![],
        }
    }

    #[test]
    fn idle_from_a_prior_turn_cannot_complete_a_new_submission() {
        let transcript = serde_json::from_value::<Vec<Message>>(json!([
            {"id": "msg_new", "type": "user"},
            {"id": "msg_idle", "type": "idle", "outcome": "succeeded"},
            {"id": "msg_old", "type": "user"}
        ]))
        .unwrap();
        assert_eq!(
            Client::complete(&spec(), "msg_new", &transcript, Outcome::Succeeded, false).unwrap(),
            None
        );
    }

    #[test]
    fn terminal_outcome_must_follow_this_delivery() {
        let submission = Submission {
            id: "msg_new".into(),
            previous_idle: Some(100.0),
        };
        let session = |idle| {
            serde_json::from_value::<Session>(json!({
                "id": "ses_example", "location": {"directory": "/work"},
                "outcome": "succeeded", "time": {"idle": idle}
            }))
            .unwrap()
        };
        assert_eq!(
            Client::new_outcome(&session(100.0), &submission, 100.0),
            None
        );
        assert_eq!(
            Client::new_outcome(&session(101.0), &submission, 102.0),
            None
        );
        assert_eq!(
            Client::new_outcome(&session(102.0), &submission, 102.0),
            Some(Outcome::Succeeded)
        );
    }

    #[test]
    fn rejects_an_assistant_that_used_another_provider() {
        let transcript = serde_json::from_value::<Vec<Message>>(json!([
            {"id": "msg_idle", "type": "idle", "outcome": "succeeded"},
            {"id": "msg_answer", "type": "assistant", "agent": "worker", "model": {"id": "coder", "providerID": "external"}, "content": []},
            {"id": "msg_new", "type": "user"}
        ])).unwrap();
        assert_eq!(
            Client::complete(&spec(), "msg_new", &transcript, Outcome::Succeeded, false)
                .unwrap_err()
                .code,
            "MODEL_NOT_ALLOWED"
        );
    }
}
