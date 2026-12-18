//! The few Bot API types and calls the bridge uses.

use anyhow::{Context as _, anyhow, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::time::Duration;
use tracing::warn;

/// An update from `getUpdates`.
#[derive(Debug, Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub edited_message: Option<Message>,
    pub channel_post: Option<Message>,
    pub edited_channel_post: Option<Message>,
}

#[derive(Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    pub title: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct User {
    pub id: i64,
    pub first_name: String,
    pub last_name: Option<String>,
    pub username: Option<String>,
}

impl User {
    /// The name Telegram shows: first and last name.
    pub fn display_name(&self) -> String {
        match &self.last_name {
            Some(last) if !last.is_empty() => format!("{} {last}", self.first_name),
            _ => self.first_name.clone(),
        }
    }
}

/// A formatting or link span, in UTF-16 units.
#[derive(Debug, Clone, Deserialize)]
pub struct Entity {
    #[serde(rename = "type")]
    pub kind: String,
    pub offset: usize,
    pub length: usize,
    pub url: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PhotoSize {
    pub file_id: String,
    pub file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct FileMeta {
    pub file_id: String,
    pub file_name: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct Sticker {
    pub emoji: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub sender_chat: Option<Chat>,
    pub author_signature: Option<String>,
    pub text: Option<String>,
    pub caption: Option<String>,
    #[serde(default)]
    pub entities: Vec<Entity>,
    #[serde(default)]
    pub caption_entities: Vec<Entity>,
    pub reply_to_message: Option<Box<Message>>,
    #[serde(default)]
    pub photo: Vec<PhotoSize>,
    pub document: Option<FileMeta>,
    pub video: Option<FileMeta>,
    pub audio: Option<FileMeta>,
    pub voice: Option<FileMeta>,
    pub animation: Option<FileMeta>,
    pub video_note: Option<FileMeta>,
    pub sticker: Option<Sticker>,
}

#[derive(Debug, Deserialize)]
struct Answer<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
    error_code: Option<i64>,
    parameters: Option<Parameters>,
}

#[derive(Debug, Deserialize)]
struct Parameters {
    retry_after: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct File {
    pub file_path: Option<String>,
}

/// A refusal from the Bot API.
#[derive(Debug)]
pub struct ApiError {
    pub code: i64,
    pub description: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Telegram refused ({}): {}", self.code, self.description)
    }
}

impl std::error::Error for ApiError {}

/// The Bot API for one bot. The token is only ever in request URLs to api.telegram.org, and
/// never logged.
pub struct Api {
    http: reqwest::Client,
    base: String,
    files: String,
}

/// How many times a call waits out a 429 before giving up.
const RETRIES: u32 = 4;

impl Api {
    pub fn new(token: &str) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("zaun-bridge")
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            http,
            base: format!("https://api.telegram.org/bot{token}/"),
            files: format!("https://api.telegram.org/file/bot{token}/"),
        })
    }

    /// Calls `method` with a JSON body.
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        body: &serde_json::Value,
        timeout: Duration,
    ) -> anyhow::Result<T> {
        self.retrying(method, || {
            self.http
                .post(format!("{}{method}", self.base))
                .json(body)
                .timeout(timeout)
        })
        .await
    }

    /// Calls `method` with a multipart form (an upload). `form` is called again on each try.
    pub async fn call_form<T: DeserializeOwned>(
        &self,
        method: &str,
        form: impl Fn() -> anyhow::Result<reqwest::multipart::Form>,
    ) -> anyhow::Result<T> {
        let mut attempt = 0;
        loop {
            let built = form()?;
            let req = self
                .http
                .post(format!("{}{method}", self.base))
                .multipart(built)
                .timeout(Duration::from_secs(300));
            match self.once::<T>(method, req).await {
                Err(Retry::After(secs)) if attempt < RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
                Err(Retry::After(_)) => bail!("{method}: still rate limited"),
                Err(Retry::Fail(e)) => return Err(e),
                Ok(v) => return Ok(v),
            }
        }
    }

    async fn retrying<T: DeserializeOwned>(
        &self,
        method: &str,
        req: impl Fn() -> reqwest::RequestBuilder,
    ) -> anyhow::Result<T> {
        let mut attempt = 0;
        loop {
            match self.once::<T>(method, req()).await {
                Err(Retry::After(secs)) if attempt < RETRIES => {
                    attempt += 1;
                    warn!(method, secs, "Telegram asked to wait");
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
                Err(Retry::After(_)) => bail!("{method}: still rate limited"),
                Err(Retry::Fail(e)) => return Err(e),
                Ok(v) => return Ok(v),
            }
        }
    }

    async fn once<T: DeserializeOwned>(
        &self,
        method: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<T, Retry> {
        // Errors from reqwest carry the URL, which holds the token: drop it.
        let res = req
            .send()
            .await
            .map_err(|e| Retry::Fail(anyhow!("{method}: {}", e.without_url())))?;
        let answer: Answer<T> = res.json().await.map_err(|e| {
            Retry::Fail(anyhow!("{method}: unreadable answer: {}", e.without_url()))
        })?;
        if answer.ok {
            return answer
                .result
                .ok_or_else(|| Retry::Fail(anyhow!("{method}: no result")));
        }
        if answer.error_code == Some(429) {
            let secs = answer.parameters.and_then(|p| p.retry_after).unwrap_or(5);
            return Err(Retry::After(secs.clamp(1, 120)));
        }
        Err(Retry::Fail(
            ApiError {
                code: answer.error_code.unwrap_or_default(),
                description: answer.description.unwrap_or_default(),
            }
            .into(),
        ))
    }

    /// Downloads a file by id (the Bot API serves files up to 20 MB).
    pub async fn download(&self, file_id: &str, max: u64) -> anyhow::Result<Vec<u8>> {
        let file: File = self
            .call(
                "getFile",
                &serde_json::json!({ "file_id": file_id }),
                Duration::from_secs(30),
            )
            .await?;
        let path = file.file_path.context("Telegram gave no file path")?;
        let mut res = self
            .http
            .get(format!("{}{path}", self.files))
            .timeout(Duration::from_secs(300))
            .send()
            .await
            .map_err(|e| anyhow!("download: {}", e.without_url()))?;
        if !res.status().is_success() {
            bail!("download: {}", res.status());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|e| anyhow!("download: {}", e.without_url()))?
        {
            bytes.extend_from_slice(&chunk);
            if bytes.len() as u64 > max {
                bail!("download: larger than {max} bytes");
            }
        }
        Ok(bytes)
    }
}

enum Retry {
    After(u64),
    Fail(anyhow::Error),
}
