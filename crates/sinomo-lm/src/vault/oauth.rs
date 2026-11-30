use super::*;
use crate::{
    LanguageModelUsageProvider, ClaudeConfig, ClaudeProvider, CodexChatGptTokens,
    ClaudeOAuthTokens, GitHubCopilotConfig, GitHubCopilotProvider, OpenAiResponsesCodexClient,
    OpenAiResponsesCodexConfig,
};
use sinomo_runtime::api::vault::{
    CredentialEffectError as Error, CredentialRefreshFuture, RenewalProtocol as Provider,
    OAuthOperation, SecretValue,
};
use serde_json::{Value, json};
use futures_util::StreamExt;
use std::time::Duration;
use zeroize::Zeroizing;

pub fn refresh_credential<'a>(
    provider: Provider,
    credential: &'a SecretValue,
) -> CredentialRefreshFuture<'a> {
    Box::pin(async move {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| Error::Unavailable)?;
        let request = match provider {
            Provider::Codex => {
                let old: CodexChatGptTokens = serde_json::from_str(credential.expose_secret())
                    .map_err(|_| Error::ReauthenticationRequired)?;
                if old.refresh_token.is_empty() {
                    return Err(Error::ReauthenticationRequired);
                }
                client.post(format!("{}/oauth/token",crate::CODEX_AUTH_ISSUER)).json(&json!({"client_id":crate::CODEX_AUTH_CLIENT_ID,"grant_type":"refresh_token","refresh_token":old.refresh_token}))
            }
            Provider::Claude => {
                let old: ClaudeOAuthTokens = serde_json::from_str(credential.expose_secret())
                    .map_err(|_| Error::ReauthenticationRequired)?;
                if old.refresh_token.is_empty() {
                    return Err(Error::ReauthenticationRequired);
                }
                client
                    .post(crate::claude::CLAUDE_OAUTH_TOKEN_URLS[0])
                    .form(&[
                        ("grant_type", "refresh_token"),
                        ("refresh_token", old.refresh_token.as_str()),
                        ("client_id", crate::CLAUDE_OAUTH_CLIENT_ID),
                    ])
            }
            Provider::GoogleCloud => {
                let old: Value = serde_json::from_str(credential.expose_secret())
                    .map_err(|_| Error::ReauthenticationRequired)?;
                let param = |k: &str| {
                    old[k]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or(Error::ReauthenticationRequired)
                };
                let mut fields = vec![
                    ("grant_type", "refresh_token"),
                    ("refresh_token", param("refresh_token")?),
                    ("client_id", param("client_id")?),
                ];
                if let Some(secret) = old["client_secret"].as_str().filter(|v| !v.is_empty()) {
                    fields.push(("client_secret", secret));
                }
                client
                    .post("https://oauth2.googleapis.com/token")
                    .form(&fields)
            }
            Provider::GitHubCopilot => return Err(Error::ReauthenticationRequired),
        };
        // Once submitted, an uncertain exchange belongs to the same reservation.
        let response = request.send().await.map_err(|_| Error::Uncertain)?;
        if !response.status().is_success() {
            return Err(if response.status().is_client_error() {
                Error::ReauthenticationRequired
            } else {
                Error::Uncertain
            });
        }
        let mut bytes = Zeroizing::new(Vec::new());
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| Error::Uncertain)?;
            if chunk.len() > 65536usize.saturating_sub(bytes.len()) {
                return Err(Error::Uncertain);
            }
            bytes.extend_from_slice(&chunk);
        }
        let reply: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Uncertain)?;
        let access = reply["access_token"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or(Error::Uncertain)?;
        let value = match provider {
            Provider::Codex => {
                let old: CodexChatGptTokens =
                    serde_json::from_str(credential.expose_secret()).map_err(|_| Error::Invalid)?;
                serde_json::to_string(&crate::codex::tokens_from_response(
                    reply["id_token"].as_str().unwrap_or(&old.id_token).into(),
                    access.into(),
                    reply["refresh_token"]
                        .as_str()
                        .unwrap_or(&old.refresh_token)
                        .into(),
                    old.account_id,
                ))
                .map_err(|_| Error::Invalid)?
            }
            Provider::Claude => {
                let old: ClaudeOAuthTokens =
                    serde_json::from_str(credential.expose_secret()).map_err(|_| Error::Invalid)?;
                let refreshed =
                    crate::claude::tokens_from_oauth_response(&reply, Some(old.refresh_token))
                        .map_err(|_| Error::Uncertain)?;
                serde_json::to_string(&refreshed).map_err(|_| Error::Invalid)?
            }
            Provider::GoogleCloud => {
                let mut old: Value =
                    serde_json::from_str(credential.expose_secret()).map_err(|_| Error::Invalid)?;
                old["access_token"] = access.into();
                old["expires_at"] = crate::unix_timestamp()
                    .saturating_add(reply["expires_in"].as_u64().ok_or(Error::Uncertain)?)
                    .into();
                if let Some(token) = reply["refresh_token"].as_str().filter(|t| !t.is_empty()) {
                    old["refresh_token"] = token.into();
                }
                old.to_string()
            }
            Provider::GitHubCopilot => return Err(Error::ReauthenticationRequired),
        };
        Ok(SecretValue::new(value))
    })
}

pub(super) async fn execute(
    provider: Provider,
    kind: OAuthOperation,
    endpoint: &str,
    input: &Value,
    secret: &str,
) -> Result<Value, Error> {
    let arguments: super::OAuthInput =
        serde_json::from_value(input.clone()).map_err(|_| Error::Invalid)?;
    let expected = super::oauth_endpoint(provider, kind, &arguments.base, &arguments.model)?;
    if endpoint != expected {
        return Err(Error::Invalid);
    }
    let url = reqwest::Url::parse(endpoint).map_err(|_| Error::Invalid)?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(Error::Invalid);
    }
    let sensitive = Zeroizing::new(secret.to_string());
    let result = tokio::task::spawn_blocking(move || {
        execute_blocking(provider, kind, arguments, &sensitive)
    })
    .await
    .map_err(|_| Error::Uncertain)??;
    let private: Value = serde_json::from_str(secret).map_err(|_| Error::Invalid)?;
    for name in [
        "access_token",
        "refresh_token",
        "id_token",
        "github_token",
        "account_id",
        "client_secret",
    ] {
        if let Some(value) = private[name].as_str().filter(|v| !v.is_empty())
            && super::executor::contains_private_media(&result, value)
        {
            return Err(Error::Invalid);
        }
    }
    Ok(result)
}

fn model_error(e: LanguageModelError) -> Error {
    match e {
        LanguageModelError::AuthenticationRequired { .. } => Error::RefreshRequired,
        _ => Error::Uncertain,
    }
}
fn as_value<T: serde::Serialize>(value: T) -> Result<Value, Error> {
    serde_json::to_value(value).map_err(|_| Error::Invalid)
}
fn execute_blocking(
    provider: Provider,
    kind: OAuthOperation,
    args: super::OAuthInput,
    secret: &str,
) -> Result<Value, Error> {
    let request = || {
        serde_json::from_value::<LanguageModelRequest>(args.arguments.clone())
            .map_err(|_| Error::Invalid)
    };
    match provider {
        Provider::Codex => {
            let client = OpenAiResponsesCodexClient::new(OpenAiResponsesCodexConfig {
                api_base_url: args.base,
                default_model: args.model.clone(),
                credentials_path: None,
                allow_credential_refresh: false,
                ..Default::default()
            })
            .with_bound_credential(secret)?;
            match kind {
                OAuthOperation::Chat => {
                    let p = crate::CodexProvider::new(
                        crate::CodexConfig {
                            default_model: args.model,
                            options: args.options,
                            ..Default::default()
                        },
                        client,
                        crate::CodexToolRegistry::new(),
                        crate::DefaultCodexPromptBuilder::default(),
                        crate::DefaultCodexContextManager::default(),
                    );
                    as_value(p.complete(&request()?).map_err(model_error)?)
                }
                OAuthOperation::Models => as_value(client.list_models().map_err(model_error)?),
                OAuthOperation::Usage => as_value(client.usage().map_err(model_error)?),
                OAuthOperation::Image | OAuthOperation::ImageEdit => {
                    let request: crate::OpenAiImageRequest =
                        serde_json::from_value(args.arguments).map_err(|_| Error::Invalid)?;
                    if (kind == OAuthOperation::Image) != request.referenced_images.is_empty() {
                        return Err(Error::Invalid);
                    }
                    as_value(
                        client
                            .generate_or_edit_image(&request)
                            .map_err(model_error)?,
                    )
                }
                OAuthOperation::Search => as_value(
                    client
                        .web_search(
                            &serde_json::from_value(args.arguments).map_err(|_| Error::Invalid)?,
                        )
                        .map_err(model_error)?,
                ),
            }
        }
        Provider::Claude => {
            let p = ClaudeProvider::new(ClaudeConfig {
                api_base_url: args.base,
                default_model: args.model,
                options: args.options,
                credentials_path: None,
                ..Default::default()
            })
            .with_bound_credential(secret)?;
            match kind {
                OAuthOperation::Chat => as_value(p.complete(&request()?).map_err(model_error)?),
                OAuthOperation::Models => as_value(p.list_models().map_err(model_error)?),
                OAuthOperation::Usage => as_value(p.usage().map_err(model_error)?),
                _ => Err(Error::Invalid),
            }
        }
        Provider::GitHubCopilot => {
            let p = GitHubCopilotProvider::new(GitHubCopilotConfig {
                api_base_url: args.base,
                default_model: args.model,
                options: args.options,
                token_store_path: None,
                ..Default::default()
            })
            .with_bound_credential(secret)?;
            match kind {
                OAuthOperation::Chat => as_value(p.complete(&request()?).map_err(model_error)?),
                OAuthOperation::Models => as_value(p.list_models().map_err(model_error)?),
                OAuthOperation::Usage => as_value(p.usage().map_err(model_error)?),
                _ => Err(Error::Invalid),
            }
        }
        Provider::GoogleCloud => Err(Error::Invalid),
    }
}
