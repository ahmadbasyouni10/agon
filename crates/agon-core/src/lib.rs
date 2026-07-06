pub mod agent;
pub mod bench;
pub mod cleanup;
pub mod evolve;
// Guided contributor exercises (a few functions left unimplemented on purpose).
// Behind a feature so the default/published build ships no unimplemented code;
// work on them with `cargo test --features exercises`.
#[cfg(feature = "exercises")]
pub mod exercises;
pub mod feedback;
pub mod judge;
pub mod patch;
pub mod race;
pub mod ratings;
pub mod synthesis;
pub mod tdd;
pub mod verify;
pub mod worktree;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const OLLAMA_CHAT_URL: &str = "http://localhost:11434/api/chat";

/// Is there a live HTTP server at `url` (used by `agon doctor` to detect a
/// running Ollama)? Any successful response counts; a connection error = down.
pub async fn ollama_is_up(url: &str) -> bool {
    reqwest::Client::new().get(url).send().await.is_ok()
}

/// The models a local Ollama has PULLED (from `/api/tags`), or `None` if Ollama
/// isn't reachable. Lets the CLI skip an `ollama:<model>` agent whose model
/// isn't installed instead of racing it to a guaranteed failure.
pub async fn ollama_models() -> Option<Vec<String>> {
    #[derive(Deserialize)]
    struct Tags {
        models: Vec<Tag>,
    }
    #[derive(Deserialize)]
    struct Tag {
        name: String,
    }
    let resp = reqwest::Client::new()
        .get("http://localhost:11434/api/tags")
        .send()
        .await
        .ok()?;
    let tags: Tags = resp.json().await.ok()?;
    Some(tags.models.into_iter().map(|t| t.name).collect())
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: Vec<Message<'a>>,
    stream: bool,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct ChatResponse {
    message: ResponseMessage,
}

#[derive(Deserialize)]
struct ResponseMessage {
    content: String,
}

/// Send a single prompt to a local Ollama model and return the reply text.
///
/// `stream: false` makes Ollama answer with one JSON object instead of a token
/// stream — the simplest shape to start from. We'll switch to streaming later,
/// once agents need to report progress live.
pub async fn chat_once(model: &str, prompt: &str) -> Result<String> {
    let request = ChatRequest {
        model,
        messages: vec![Message {
            role: "user",
            content: prompt,
        }],
        stream: false,
    };

    let response = reqwest::Client::new()
        .post(OLLAMA_CHAT_URL)
        .json(&request)
        .send()
        .await
        .context("could not reach Ollama at localhost:11434 — is `ollama serve` running?")?
        .error_for_status()
        .context("Ollama returned an error status (is the model pulled?)")?
        .json::<ChatResponse>()
        .await
        .context("Ollama reply did not match the expected JSON shape")?;

    Ok(response.message.content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_serializes_to_ollama_shape() {
        let request = ChatRequest {
            model: "qwen3.5:9b",
            messages: vec![Message {
                role: "user",
                content: "hi",
            }],
            stream: false,
        };
        let json = serde_json::to_value(&request).unwrap();

        assert_eq!(json["model"], "qwen3.5:9b");
        assert_eq!(json["messages"][0]["role"], "user");
        assert_eq!(json["messages"][0]["content"], "hi");
        assert_eq!(json["stream"], false);
    }
}
