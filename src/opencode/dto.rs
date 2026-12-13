use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelRef {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct PermissionRule {
    pub action: String,
    pub resource: String,
    pub effect: &'static str,
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Location {
    pub directory: String,
}

#[derive(Debug)]
pub struct SessionSpec {
    pub id: String,
    pub directory: String,
    pub title: String,
    pub agent: String,
    pub model: ModelRef,
    pub permissions: Vec<PermissionRule>,
}

#[derive(Serialize)]
pub(super) struct CreateSession<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub location: Location,
    pub agent: &'a str,
    pub model: &'a ModelRef,
    pub permissions: &'a [PermissionRule],
}

#[derive(Deserialize)]
pub(super) struct Envelope<T> {
    pub data: T,
}

#[derive(Deserialize)]
pub(super) struct MessagePage {
    pub data: Vec<Message>,
    #[serde(default)]
    pub cursor: PageCursor,
}

#[derive(Default, Deserialize)]
pub(super) struct PageCursor {
    pub next: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ServerInfo {
    pub version: String,
}

#[derive(Deserialize)]
pub(super) struct Session {
    pub id: String,
    pub location: Location,
    pub model: Option<ModelRef>,
    pub agent: Option<String>,
    pub outcome: Option<Outcome>,
    #[serde(default)]
    pub time: SessionTime,
}

#[derive(Default, Deserialize)]
pub(super) struct SessionTime {
    pub idle: Option<f64>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Succeeded,
    Failed,
    Interrupted,
}

#[derive(Deserialize)]
pub(super) struct Identified {
    pub id: String,
}

#[derive(Deserialize)]
pub(super) struct ModelInfo {
    pub id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    pub enabled: bool,
}

#[derive(Serialize)]
pub(super) struct Prompt<'a> {
    pub id: &'a str,
    pub text: &'a str,
}

#[derive(Debug, Deserialize)]
pub(super) struct Message {
    pub id: String,
    pub time: Option<MessageTime>,
    #[serde(flatten)]
    pub kind: MessageKind,
}

#[derive(Debug, Deserialize)]
pub(super) struct MessageTime {
    pub created: f64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub(super) enum MessageKind {
    User,
    Assistant {
        agent: String,
        model: ModelRef,
        content: Vec<Part>,
        tokens: Option<TokenCounts>,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Part {
    Text {
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub(super) struct Interrupt {
    pub interrupted: bool,
}
