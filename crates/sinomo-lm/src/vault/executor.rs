//! Outbound provider protocol adapter for authorized vault effects.
use futures_util::StreamExt;
use serde_json::{Value, json};
use sinomo_runtime::api::vault::{
    ApiKeyProvider as Provider, CredentialEffectError as Error, CredentialEffectFuture,
    SecretValue, VaultAction,
};
use std::time::Duration;
use zeroize::Zeroizing;

const MAX_REPLY: usize = 8 * 1024 * 1024;

pub fn execute_credential_effect<'a>(
    action: &'a VaultAction,
    secret: &'a SecretValue,
) -> CredentialEffectFuture<'a> {
    Box::pin(execute(action, secret.expose_secret()))
}

async fn execute(action: &VaultAction, secret: &str) -> Result<Value, Error> {
    if secret.is_empty() {
        return Err(Error::Invalid);
    }
    if let VaultAction::OpenAiHosted {
        kind,
        endpoint,
        arguments,
    } = action
    {
        return hosted_openai(*kind, endpoint, arguments, secret).await;
    }
    if let VaultAction::OAuth {
        provider,
        kind,
        endpoint,
        input,
    } = action
    {
        return super::oauth::execute(*provider, *kind, endpoint, input, secret).await;
    }
    let url = reqwest::Url::parse(action.destination()).map_err(|_| Error::Invalid)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Invalid);
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(85))
        .build()
        .map_err(|_| Error::Unavailable)?;
    let (provider, request, wire) = match action {
        VaultAction::Record { .. }
        | VaultAction::DescribeRecord
        | VaultAction::Firebase { .. }
        | VaultAction::Voice { .. }
        | VaultAction::OAuth { .. }
        | VaultAction::OpenAiHosted { .. } => return Err(Error::Invalid),
        VaultAction::ProviderModels {
            provider, cursor, ..
        } => {
            if !url.path().ends_with("/models") {
                return Err(Error::Invalid);
            }
            let mut request = client.get(url);
            if let Some(cursor) = cursor {
                if cursor.is_empty() || cursor.len() > 4096 {
                    return Err(Error::Invalid);
                }
                let key = if *provider == Provider::Gemini {
                    "pageToken"
                } else {
                    "after_id"
                };
                request = request.query(&[(key, cursor)]);
            }
            (*provider, request, "models")
        }
        VaultAction::ProviderChat { .. } | VaultAction::DeepSeekChat { .. } => {
            let (provider, payload) = match action {
                VaultAction::DeepSeekChat { payload, .. } => (Provider::Deepseek, payload),
                VaultAction::ProviderChat {
                    provider, payload, ..
                } => (*provider, payload),
                _ => unreachable!(),
            };
            if payload["stream"] == true {
                return Err(Error::Invalid);
            }
            let wire = match provider {
                Provider::Openai | Provider::Grok
                    if url.path().ends_with("/responses") && payload.get("input").is_some() =>
                {
                    "responses"
                }
                Provider::Deepseek | Provider::Anthropic
                    if url.path().ends_with("/v1/messages") && payload["messages"].is_array() =>
                {
                    "messages"
                }
                Provider::Nvidia | Provider::Deepseek | Provider::Kimi
                    if url.path().ends_with("/chat/completions")
                        && payload["messages"].is_array() =>
                {
                    "chat"
                }
                Provider::Gemini
                    if url.path().ends_with(":generateContent")
                        && payload["contents"].is_array() =>
                {
                    "gemini"
                }
                _ => return Err(Error::Invalid),
            };
            (provider, client.post(url).json(payload), wire)
        }
    };
    let authenticated = match provider {
        Provider::Anthropic => messages_headers(request, secret),
        Provider::Deepseek if wire == "messages" => messages_headers(request, secret),
        Provider::Gemini => request.header("x-goog-api-key", secret),
        _ => request.bearer_auth(secret),
    };
    let response = authenticated.send().await.map_err(|e| {
        if e.is_connect() {
            Error::Unavailable
        } else {
            Error::Uncertain
        }
    })?;
    if !response.status().is_success() {
        return Err(Error::Upstream(response.status().as_u16()));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| Error::Uncertain)?;
        if chunk.len() > MAX_REPLY.saturating_sub(bytes.len()) {
            return Err(Error::Invalid);
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
    if contains_secret(&value, secret) || value.get("error").is_some_and(|e| !e.is_null()) {
        return Err(Error::Invalid);
    }
    let fields: &[&str] = match wire {
        "responses" if value["output"].is_array() => &["output", "usage", "model", "id", "status"],
        "messages" if value["content"].is_array() => {
            &["content", "usage", "model", "stop_reason", "id"]
        }
        "chat" if value["choices"].is_array() => &["choices", "usage", "model", "id"],
        "gemini" if value["candidates"].is_array() => &[
            "candidates",
            "usageMetadata",
            "modelVersion",
            "promptFeedback",
        ],
        "models" => return project_catalog(provider, &value),
        _ => return Err(Error::Invalid),
    };
    Ok(Value::Object(
        fields
            .iter()
            .filter_map(|&k| value.get(k).cloned().map(|v| (k.into(), v)))
            .collect(),
    ))
}
fn messages_headers(request: reqwest::RequestBuilder, secret: &str) -> reqwest::RequestBuilder {
    request
        .header("x-api-key", secret)
        .header("anthropic-version", "2023-06-01")
}
fn project_catalog(provider: Provider, value: &Value) -> Result<Value, Error> {
    if provider == Provider::Gemini {
        let models=value["models"].as_array().ok_or(Error::Invalid)?.iter()
            .map(|v|json!({"name":v["name"],"supportedGenerationMethods":v["supportedGenerationMethods"]})).collect::<Vec<_>>();
        Ok(json!({"models":models,"nextPageToken":value["nextPageToken"]}))
    } else {
        let models = value["data"]
            .as_array()
            .ok_or(Error::Invalid)?
            .iter()
            .map(|v| json!({"id":v["id"]}))
            .collect::<Vec<_>>();
        Ok(json!({"data":models,"last_id":value["last_id"],"has_more":value["has_more"]}))
    }
}
pub(super) fn contains_secret(value: &Value, secret: &str) -> bool {
    match value {
        Value::String(text) => text.contains(secret),
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.contains(secret) || contains_secret(v, secret)),
        Value::Array(values) => values.iter().any(|v| contains_secret(v, secret)),
        _ => false,
    }
}

async fn hosted_openai(
    kind: sinomo_runtime::api::vault::HostedOperation,
    endpoint: &str,
    arguments: &Value,
    secret: &str,
) -> Result<Value, Error> {
    use crate::{OpenAiProvider, OpenAiConfig};
    use sinomo_runtime::api::vault::HostedOperation;
    let url = reqwest::Url::parse(endpoint).map_err(|_| Error::Invalid)?;
    if url.scheme() != "https"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(Error::Invalid);
    }
    let suffix = match kind {
        HostedOperation::Image => "/images/generations",
        HostedOperation::ImageEdit => "/images/edits",
        HostedOperation::Search => "/responses",
    };
    let base = endpoint
        .strip_suffix(suffix)
        .ok_or(Error::Invalid)?
        .to_owned();
    let args = arguments.clone();
    let token = Zeroizing::new(secret.to_string());
    let result = tokio::task::spawn_blocking(move || {
        let provider = OpenAiProvider::new(OpenAiConfig {
            api_base_url: base,
            api_key: Some(token.to_string()),
            credentials_path: None,
            ..Default::default()
        })
        .with_private_http()?;
        let value = match kind {
            HostedOperation::Image | HostedOperation::ImageEdit => {
                let request: crate::OpenAiImageRequest =
                    serde_json::from_value(args).map_err(|_| Error::Invalid)?;
                if (kind == HostedOperation::Image) != request.referenced_images.is_empty() {
                    return Err(Error::Invalid);
                }
                serde_json::to_value(
                    provider
                        .generate_or_edit_image(&request)
                        .map_err(|_| Error::Uncertain)?,
                )
            }
            HostedOperation::Search => serde_json::to_value(
                provider
                    .web_search(&serde_json::from_value(args).map_err(|_| Error::Invalid)?)
                    .map_err(|_| Error::Uncertain)?,
            ),
        };
        value.map_err(|_| Error::Invalid)
    })
    .await
    .map_err(|_| Error::Uncertain)??;
    if contains_private_media(&result, secret) {
        return Err(Error::Invalid);
    }
    Ok(result)
}

/// An image is transferred as base64. Check the bytes too so an upstream
/// error returned as image data cannot carry a literal credential to the client.
pub(super) fn contains_private_media(result: &Value, secret: &str) -> bool {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    if secret.is_empty() {
        return false;
    }
    contains_secret(result, secret)
        || result
            .get("bytes")
            .and_then(Value::as_str)
            .is_some_and(|encoded| {
                STANDARD.decode(encoded).map_or(true, |data| {
                    data.windows(secret.len())
                        .any(|window| window == secret.as_bytes())
                })
            })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_media_response_cannot_return_a_literal_token_as_image_bytes() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let token = "private-fixture";
        assert!(contains_private_media(
            &json!({"bytes":STANDARD.encode(format!("error: {token}"))}),
            token
        ));
        assert!(!contains_private_media(
            &json!({"bytes":STANDARD.encode(b"safe-fixture")}),
            token
        ));
    }
}
