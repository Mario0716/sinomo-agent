use super::*;
use vault::{
    CredentialEffectError as Error, CredentialEffects, CredentialEffectFuture, EffectIdentity,
    SecretValue,
};
use std::{collections::BTreeMap, sync::Mutex};
use tokio::sync::{mpsc, oneshot};
use zeroize::Zeroizing;

#[derive(Default)]
struct Host {
    live: Arc<Mutex<BTreeMap<Id, Worker>>>,
}
struct Worker {
    identity: EffectIdentity,
    endpoint: String,
    provider: VoiceProvider,
    tx: mpsc::Sender<(VoiceCommand, oneshot::Sender<Result<Value, Error>>)>,
    abort: tokio::task::AbortHandle,
}
pub fn new_effect_host() -> Arc<dyn CredentialEffects> {
    Arc::new(Host::default())
}
impl CredentialEffects for Host {
    fn execute<'a>(
        &'a self,
        identity: &'a EffectIdentity,
        action: &'a VaultAction,
        secret: &'a SecretValue,
    ) -> CredentialEffectFuture<'a> {
        Box::pin(async move {
            match action {
                VaultAction::Voice {
                    provider,
                    endpoint,
                    handle,
                    command,
                } => {
                    self.voice(identity, *provider, endpoint, handle, command, secret)
                        .await
                }
                _ => crate::vault::execute_credential_effect(action, secret).await,
            }
        })
    }
    fn invalidate(&self, item: Option<&ItemRef>, keep: Option<u64>) {
        if let Ok(mut live) = self.live.lock() {
            live.retain(|_, s| {
                if item.is_none()
                    || (item == Some(&s.identity.item) && keep != Some(s.identity.policy_revision))
                {
                    s.abort.abort();
                    false
                } else {
                    true
                }
            });
        }
    }
}
impl Host {
    async fn voice(
        &self,
        identity: &EffectIdentity,
        p: VoiceProvider,
        url: &str,
        id: &Option<VoiceHandle>,
        command: &VoiceCommand,
        secret: &SecretValue,
    ) -> Result<Value, Error> {
        if let VoiceCommand::Open { config } = command {
            if id.is_some() {
                return Err(Error::Invalid);
            }
            let mut config: RealtimeAudioSessionConfig =
                serde_json::from_value(config.clone()).map_err(|_| Error::Invalid)?;
            if provider(config.provider).ok() != Some(p)
                || config.api_key.is_some()
                || !config.headers.is_empty()
                || endpoint(&config).ok().as_deref() != Some(url)
            {
                return Err(Error::Invalid);
            }
            let parsed = reqwest::Url::parse(url).map_err(|_| Error::Invalid)?;
            if !matches!(parsed.scheme(), "https" | "wss")
                || parsed.password().is_some()
                || !parsed.username().is_empty()
                || parsed.fragment().is_some()
            {
                return Err(Error::Invalid);
            }
            if matches!(config.transport, RealtimeAudioTransport::WebRtc { .. }) {
                let side = reqwest::Url::parse(
                    &config
                        .sideband_websocket_url("checked")
                        .map_err(|_| Error::Invalid)?,
                )
                .map_err(|_| Error::Invalid)?;
                if parsed.scheme() != "https"
                    || side.scheme() != "wss"
                    || side.host() != parsed.host()
                    || side.port_or_known_default() != parsed.port_or_known_default()
                    || !side.username().is_empty()
                    || side.password().is_some()
                {
                    return Err(Error::Invalid);
                }
            } else if parsed.scheme() != "wss" {
                return Err(Error::Invalid);
            }
            let mut redact = Vec::new();
            match p {
                VoiceProvider::OpenAi => {
                    redact.push(Zeroizing::new(secret.expose_secret().to_string()));
                    config.api_key = Some(secret.expose_secret().into());
                }
                VoiceProvider::Codex => {
                    let tokens: crate::CodexChatGptTokens =
                        serde_json::from_str(secret.expose_secret())
                            .map_err(|_| Error::ReauthenticationRequired)?;
                    if !crate::codex::realtime_token_outlives_a_session(&tokens.access_token) {
                        return Err(Error::RefreshRequired);
                    }
                    redact.push(Zeroizing::new(tokens.refresh_token));
                    redact.push(Zeroizing::new(tokens.id_token));
                    redact.push(Zeroizing::new(tokens.access_token.clone()));
                    config.api_key = Some(tokens.access_token);
                    if let Some(id) = tokens.account_id {
                        config.headers.insert("ChatGPT-Account-ID".into(), id);
                    }
                    if tokens.chatgpt_account_is_fedramp {
                        config
                            .headers
                            .insert("X-OpenAI-Fedramp".into(), "true".into());
                    }
                }
            }
            config.connect_timeout_ms =
                Some(config.connect_timeout_ms.unwrap_or(15_000).clamp(1, 30_000));
            let session = Id::generate();
            let handle = VoiceHandle {
                node: identity.node.clone(),
                session: session.clone(),
            };
            let (ready, opened) = oneshot::channel();
            let (start, begin) = oneshot::channel();
            let (tx, mut commands) =
                mpsc::channel::<(VoiceCommand, oneshot::Sender<Result<Value, Error>>)>(8);
            {
                let mut live = self.live.lock().map_err(|_| Error::Unavailable)?;
                if live.len() >= 32 {
                    return Err(Error::Unavailable);
                }
                let all = Arc::downgrade(&self.live);
                let route = handle.clone();
                let worker = tokio::spawn(async move {
                    if begin.await.is_err() {
                        return;
                    }
                    if let Ok(mut upstream) = RealtimeAudioSession::connect(config).await {
                        let call = upstream.negotiated_call().map(|c| RealtimeWebrtcCall {
                            answer_sdp: c.answer_sdp.clone(),
                            call_id: route.session.to_string(),
                        });
                        let summary = serde_json::to_value(Opened {
                            call,
                            handle: route.clone(),
                            negotiated: upstream.audio_plane() == RealtimeAudioPlane::Negotiated,
                        })
                        .map_err(|_| Error::Invalid);
                        let summary = summary.and_then(|v| sanitize(v, &redact));
                        if ready.send(summary).is_ok() {
                            while let Ok(Some((command, reply))) =
                                tokio::time::timeout(Duration::from_secs(45), commands.recv()).await
                            {
                                let closing = matches!(command, VoiceCommand::Close);
                                let value = apply(&mut upstream, command)
                                    .await
                                    .and_then(|v| sanitize(v, &redact));
                                let _ = reply.send(value);
                                if closing {
                                    break;
                                }
                            }
                        }
                        let _ = upstream.close().await;
                    } else {
                        let _ = ready.send(Err(Error::Unavailable));
                    }
                    if let Some(all) = all.upgrade()
                        && let Ok(mut guard) = all.lock()
                    {
                        guard.remove(&route.session);
                    }
                });
                live.insert(
                    session,
                    Worker {
                        identity: identity.clone(),
                        endpoint: url.into(),
                        provider: p,
                        tx,
                        abort: worker.abort_handle(),
                    },
                );
                let _ = start.send(());
            }
            return opened.await.map_err(|_| Error::Uncertain)?;
        }
        let handle = id.as_ref().ok_or(Error::Invalid)?;
        if handle.node != identity.node {
            return Err(Error::Invalid);
        }
        let tx = {
            let live = self.live.lock().map_err(|_| Error::Unavailable)?;
            let worker = live.get(&handle.session).ok_or(Error::Unavailable)?;
            if worker.identity != *identity || worker.endpoint != url || worker.provider != p {
                return Err(Error::Invalid);
            }
            worker.tx.clone()
        };
        let (reply, result) = oneshot::channel();
        tx.try_send((command.clone(), reply))
            .map_err(|_| Error::Unavailable)?;
        result.await.map_err(|_| Error::Uncertain)?
    }
}
fn sanitize(v: Value, tokens: &[Zeroizing<String>]) -> Result<Value, Error> {
    if tokens
        .iter()
        .filter(|t| !t.is_empty())
        .any(|t| crate::vault::executor::contains_secret(&v, t))
    {
        Err(Error::Invalid)
    } else {
        Ok(v)
    }
}
async fn apply(s: &mut RealtimeAudioSession, command: VoiceCommand) -> Result<Value, Error> {
    match command {
        VoiceCommand::Audio { data, force_listen } => {
            s.send_audio(&RealtimeAudioInputChunk {
                audio: data,
                force_listen,
            })
            .await
        }
        VoiceCommand::Video { data, metadata } => {
            let m: VideoMetadata = serde_json::from_value(metadata).map_err(|_| Error::Invalid)?;
            s.send_encoded_video_frame(&RealtimeEncodedVideoFrameInput {
                image: data.into(),
                format: m.format,
                width: m.width,
                height: m.height,
                detail: m.detail,
                sequence: m.sequence,
                timestamp_ms: m.timestamp_ms,
            })
            .await
        }
        VoiceCommand::Tool {
            call_id,
            output,
            respond,
        } => s.send_tool_result(&call_id, &output, respond).await,
        VoiceCommand::Flush => s.flush_turn().await,
        VoiceCommand::Respond => s.request_response().await,
        VoiceCommand::Close => return Ok(Value::Null),
        VoiceCommand::Receive { timeout_ms } => {
            let event = match s
                .receive_event_with_timeout(Duration::from_millis(timeout_ms.min(60_000)))
                .await
            {
                Ok(event) => event,
                Err(RealtimeAudioError::Timeout { .. }) => return Ok(Value::Null),
                Err(_) => return Err(Error::Uncertain),
            };
            return public_event(event);
        }
        VoiceCommand::Open { .. } => return Err(Error::Invalid),
    }
    .map_err(|_| Error::Uncertain)?;
    Ok(Value::Null)
}

fn public_event(event: RealtimeAudioEvent) -> Result<Value, Error> {
    let visible = match event {
        RealtimeAudioEvent::Raw { .. } => return Ok(Value::Null),
        RealtimeAudioEvent::SessionCreated { prompt_length, .. } => {
            RealtimeAudioEvent::SessionCreated {
                provider_session_id: None,
                prompt_length,
            }
        }
        RealtimeAudioEvent::Error { .. } => return Err(Error::Uncertain),
        RealtimeAudioEvent::Closed { .. } => RealtimeAudioEvent::Closed {
            reason: "Provider closed the session".into(),
        },
        event => event,
    };
    serde_json::to_value(visible).map_err(|_| Error::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_voice_events_and_upstream_session_handles_stay_on_the_executor() {
        let raw = RealtimeAudioEvent::Raw {
            event_type: "session".into(),
            value: serde_json::json!({"ephemeral_token":"fixture"}),
        };
        assert!(public_event(raw).unwrap().is_null());
        let event = RealtimeAudioEvent::SessionCreated {
            provider_session_id: Some("upstream-session-fixture".into()),
            prompt_length: Some(7),
        };
        let visible = public_event(event).unwrap();
        assert!(visible.get("provider_session_id").is_none());
        assert_eq!(visible["prompt_length"], 7);
    }
}
