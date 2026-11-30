//! Keep the authenticated provider socket on the approved credential replica.
//! Only typed media and conversation controls cross the client boundary.
use crate::realtime_audio::*;
use sinomo_runtime::{
    api::vault::{self, ItemRef, VaultAction, VoiceCommand, VoiceHandle, VoiceProvider},
    core::Id,
    local::SinomoDataDir,
};
use serde::{Serialize, Deserialize};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

fn invalid(detail: impl Into<String>) -> RealtimeAudioError {
    RealtimeAudioError::InvalidConfig {
        detail: detail.into(),
    }
}
fn provider(p: RealtimeAudioProvider) -> Result<VoiceProvider, RealtimeAudioError> {
    match p {
        RealtimeAudioProvider::OpenAi => Ok(VoiceProvider::OpenAi),
        RealtimeAudioProvider::Codex => Ok(VoiceProvider::Codex),
        _ => Err(invalid("Unsupported protected realtime provider.")),
    }
}
pub fn endpoint(config: &RealtimeAudioSessionConfig) -> Result<String, RealtimeAudioError> {
    Ok(match config.transport {
        RealtimeAudioTransport::WebSocket => config.websocket_url()?,
        RealtimeAudioTransport::WebRtc { .. } => config.realtime_call_url(),
    })
}
pub fn default_endpoints(p: VoiceProvider, base: Option<&str>) -> Vec<String> {
    let which = match p {
        VoiceProvider::OpenAi => RealtimeAudioProvider::OpenAi,
        VoiceProvider::Codex => RealtimeAudioProvider::Codex,
    };
    let mut config = RealtimeAudioSessionConfig::new(which, which.default_model());
    if p == VoiceProvider::OpenAi {
        config.api_base_url = base.map(str::to_owned);
    }
    let mut urls = Vec::new();
    if let Ok(url) = endpoint(&config) {
        urls.push(url);
    }
    urls.push(config.realtime_call_url());
    urls
}
pub fn binding(
    data: &SinomoDataDir,
    config: &mut RealtimeAudioSessionConfig,
) -> Result<Option<ItemRef>, RealtimeAudioError> {
    if config.provider == RealtimeAudioProvider::MiniCpmO {
        return Ok(None);
    }
    let (models, cutover) = super::provider_configuration(data)
        .map_err(|_| invalid("Cannot verify the configured voice account."))?;
    let p = config.provider.provider_id();
    let account = if models.default_provider.as_deref() == Some(p) {
        models.default_account.as_deref()
    } else {
        None
    };
    if let Some(account) = crate::provider_account_config(&models, p, account)
        && let Some(value) = account.credential_ref.as_deref()
    {
        if config.provider == RealtimeAudioProvider::OpenAi && config.api_base_url.is_none() {
            config.api_base_url = account.api_base_url.clone();
        }
        return ItemRef::parse(value)
            .map(Some)
            .ok_or_else(|| invalid("Invalid voice credential reference."));
    }
    if cutover
        || models
            .accounts
            .iter()
            .any(|a| a.provider == p && a.credential_ref.is_some())
    {
        return Err(invalid("Connect and select a vault-backed voice account."));
    }
    Ok(None)
}

type Dispatch = dyn Fn(ItemRef, VaultAction) -> Result<Value, String> + Send + Sync;
#[derive(Serialize, Deserialize)]
struct Opened {
    handle: VoiceHandle,
    call: Option<RealtimeWebrtcCall>,
    negotiated: bool,
}
#[derive(Serialize, Deserialize)]
struct VideoMetadata {
    format: RealtimeVideoFrameFormat,
    width: Option<u32>,
    height: Option<u32>,
    detail: RealtimeVideoFrameDetail,
    sequence: u64,
    timestamp_ms: Option<u64>,
}
pub async fn connect(
    config: RealtimeAudioSessionConfig,
    reference: ItemRef,
    dispatch: Arc<Dispatch>,
) -> Result<Box<dyn RealtimeSession>, RealtimeAudioError> {
    let p = provider(config.provider)?;
    let target = endpoint(&config)?;
    if config.api_key.is_some() || !config.headers.is_empty() {
        return Err(invalid(
            "Credential-bearing options must stay on the vault replica.",
        ));
    }
    let open = VaultAction::Voice {
        provider: p,
        endpoint: target.clone(),
        handle: None,
        command: VoiceCommand::Open {
            config: serde_json::to_value(&config)
                .map_err(|_| invalid("Invalid voice settings."))?,
        },
    };
    let invoke = dispatch.clone();
    let item = reference.clone();
    let value = tokio::task::spawn_blocking(move || invoke(item, open))
        .await
        .map_err(|_| invalid("Voice executor unavailable."))?
        .map_err(invalid)?;
    let opened: Opened =
        serde_json::from_value(value).map_err(|_| invalid("Invalid voice session reply."))?;
    Ok(Box::new(ClientSession {
        config,
        reference,
        dispatch,
        endpoint: target,
        opened,
        provider: p,
    }))
}
struct ClientSession {
    config: RealtimeAudioSessionConfig,
    reference: ItemRef,
    dispatch: Arc<Dispatch>,
    endpoint: String,
    opened: Opened,
    provider: VoiceProvider,
}
impl ClientSession {
    async fn call(&self, command: VoiceCommand) -> Result<Value, RealtimeAudioError> {
        let item = self.reference.clone();
        let invoke = self.dispatch.clone();
        let action = VaultAction::Voice {
            provider: self.provider,
            endpoint: self.endpoint.clone(),
            handle: Some(self.opened.handle.clone()),
            command,
        };
        tokio::task::spawn_blocking(move || invoke(item, action))
            .await
            .map_err(|_| invalid("Voice executor unavailable."))?
            .map_err(invalid)
    }
}
impl RealtimeSession for ClientSession {
    fn config(&self) -> &RealtimeAudioSessionConfig {
        &self.config
    }
    fn audio_plane(&self) -> RealtimeAudioPlane {
        if self.opened.negotiated {
            RealtimeAudioPlane::Negotiated
        } else {
            RealtimeAudioPlane::Session
        }
    }
    fn negotiated_call(&self) -> Option<&RealtimeWebrtcCall> {
        self.opened.call.as_ref()
    }
    fn send_audio<'a>(
        &'a mut self,
        c: &'a RealtimeAudioInputChunk,
    ) -> RealtimeSessionFuture<'a, ()> {
        Box::pin(async move {
            self.call(VoiceCommand::Audio {
                data: c.audio.clone(),
                force_listen: c.force_listen,
            })
            .await
            .map(drop)
        })
    }
    fn send_video_frame<'a>(
        &'a mut self,
        f: &'a RealtimeVideoFrameInput,
    ) -> RealtimeSessionFuture<'a, ()> {
        Box::pin(async move { self.send_video_frame_and_return_encoded(f).await.map(drop) })
    }
    fn send_video_frame_and_return_encoded<'a>(
        &'a mut self,
        f: &'a RealtimeVideoFrameInput,
    ) -> RealtimeSessionFuture<'a, RealtimeEncodedVideoFrameInput> {
        Box::pin(async move {
            let encoded = encode_realtime_video_frame(
                f,
                self.config
                    .input_video
                    .as_ref()
                    .ok_or_else(|| invalid("Video is not enabled."))?,
            )?;
            self.send_encoded_video_frame(&encoded).await?;
            Ok(encoded)
        })
    }
    fn send_encoded_video_frame<'a>(
        &'a mut self,
        f: &'a RealtimeEncodedVideoFrameInput,
    ) -> RealtimeSessionFuture<'a, ()> {
        Box::pin(async move {
            let metadata = serde_json::to_value(VideoMetadata {
                format: f.format,
                width: f.width,
                height: f.height,
                detail: f.detail,
                sequence: f.sequence,
                timestamp_ms: f.timestamp_ms,
            })
            .map_err(|_| invalid("Invalid video metadata."))?;
            self.call(VoiceCommand::Video {
                data: f.image.to_vec(),
                metadata,
            })
            .await
            .map(drop)
        })
    }
    fn send_tool_result<'a>(
        &'a mut self,
        id: &'a str,
        output: &'a str,
        respond: bool,
    ) -> RealtimeSessionFuture<'a, ()> {
        Box::pin(async move {
            self.call(VoiceCommand::Tool {
                call_id: id.into(),
                output: output.into(),
                respond,
            })
            .await
            .map(drop)
        })
    }
    fn flush_turn(&mut self) -> RealtimeSessionFuture<'_, ()> {
        Box::pin(async move { self.call(VoiceCommand::Flush).await.map(drop) })
    }
    fn request_response(&mut self) -> RealtimeSessionFuture<'_, ()> {
        Box::pin(async move { self.call(VoiceCommand::Respond).await.map(drop) })
    }
    fn receive_event(&mut self) -> RealtimeSessionFuture<'_, RealtimeAudioEvent> {
        let timeout = self.config.receive_timeout();
        self.receive_event_with_timeout(timeout)
    }
    fn receive_event_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> RealtimeSessionFuture<'_, RealtimeAudioEvent> {
        Box::pin(async move {
            let value = self
                .call(VoiceCommand::Receive {
                    timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                })
                .await?;
            if value.is_null() {
                return Err(RealtimeAudioError::Timeout {
                    timeout_ms: timeout.as_millis(),
                });
            }
            serde_json::from_value(value).map_err(|_| invalid("Invalid protected voice event."))
        })
    }
    fn close(&mut self) -> RealtimeSessionFuture<'_, ()> {
        Box::pin(async move { self.call(VoiceCommand::Close).await.map(drop) })
    }
}

#[cfg(feature = "vault-executor")]
mod host;
#[cfg(feature = "vault-executor")]
pub use host::new_effect_host;
