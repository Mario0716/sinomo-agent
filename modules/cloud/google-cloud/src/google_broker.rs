//! The credential executor imports only this domain adapter from Google Cloud.
//! Site ownership and action semantics are shared with interactive Hosting.
use super::{
    google::{Error, Google},
    hosting::{Hosting, Site},
};
use serde_json::{Value, json};
use sinomo_module_api::vault::{FirebaseAction, FirebaseSite};
use sinomo_runtime::api::vault::{CredentialEffectError as Failure, SecretValue, VaultAction};

pub async fn protected_site<'a>(
    action: &'a VaultAction,
    credential: &'a SecretValue,
    guard: &'a sinomo_runtime::api::vault::CredentialGuard<'a>,
) -> Result<Value, Failure> {
    protected_site_at(&Google::new(), action, credential, Some(guard)).await
}
pub(crate) async fn protected_site_at<'g>(
    google: &Google,
    request: &VaultAction,
    credential: &SecretValue,
    guard: Option<&'g sinomo_runtime::api::vault::CredentialGuard<'g>>,
) -> Result<Value, Failure> {
    let VaultAction::Firebase {
        endpoint,
        site,
        action,
        expected_release,
        version,
        confirm_site,
    } = request
    else {
        return Err(Failure::Invalid);
    };
    if site.destination().as_ref() != Some(endpoint) {
        return Err(Failure::Invalid);
    }
    let private: Value = serde_json::from_str(credential.expose_secret())
        .map_err(|_| Failure::ReauthenticationRequired)?;
    let bound: FirebaseSite = serde_json::from_value(private["site"].clone())
        .map_err(|_| Failure::ReauthenticationRequired)?;
    let allowed: Vec<FirebaseAction> = serde_json::from_value(private["actions"].clone())
        .map_err(|_| Failure::ReauthenticationRequired)?;
    if bound != *site || !allowed.contains(action) {
        return Err(Failure::Invalid);
    }
    let token = private["access_token"].as_str().filter(|v| !v.is_empty());
    if token.is_none()
        || private["expires_at"].as_i64().unwrap_or(0)
            <= time::OffsetDateTime::now_utc().unix_timestamp() + 60
    {
        return Err(Failure::RefreshRequired);
    }
    let input = json!({"project":site.project,"site":site.site,"identity":site.identity,"owner":site.owner,"expectedRelease":expected_release,"version":version,"confirmSite":confirm_site});
    let target = Site::from_input(&site.owner, &input).map_err(|_| Failure::Invalid)?;
    let mut hosting =
        Hosting::manual(google, token.ok_or(Failure::RefreshRequired)?).with_guard(guard);
    let effect=async {
        if *action==FirebaseAction::Inspect {
            hosting.owned(&target).await?;
            let latest=hosting.latest(&site.site).await?;
            let previous=if latest["type"]=="SITE_DISABLE" && allowed.contains(&FirebaseAction::Restore){hosting.previous(&site.site).await?}else{Value::Null};
            return Ok(json!({"live":!latest.is_null() && latest["type"]!="SITE_DISABLE","release":latest["name"],"restorableVersion":previous["version"]["name"]}));
        }
        let result=hosting.change(action.as_str(),&target,&input,&input["expectedRelease"]).await?;
        Ok(json!({"release":result["name"]}))
    }.await;
    let value = effect.map_err(|e| match e {
        Error::Http(401) if *action == FirebaseAction::Inspect => Failure::RefreshRequired,
        Error::Http(code) => Failure::Upstream(code),
        Error::Message(_) => Failure::Invalid,
        _ => Failure::Uncertain,
    })?;
    let bytes = serde_json::to_string(&value).map_err(|_| Failure::Invalid)?;
    if bytes.len() > 4096
        || ["access_token", "refresh_token", "client_secret"]
            .iter()
            .filter_map(|k| private[k].as_str())
            .any(|token| !token.is_empty() && bytes.contains(token))
    {
        return Err(Failure::Invalid);
    }
    Ok(value)
}

pub async fn redeem_firebase(
    proof: &sinomo_module_api::vault::FirebaseProof,
    code: &str,
    secret: Option<&str>,
) -> Result<SecretValue, Failure> {
    redeem_at(&Google::new(), proof, code, secret).await
}
pub(crate) async fn redeem_at(
    google: &Google,
    proof: &sinomo_module_api::vault::FirebaseProof,
    code: &str,
    secret: Option<&str>,
) -> Result<SecretValue, Failure> {
    use crate::google::{OAuthClient, redirect_uri};
    redirect_uri(&proof.redirect).map_err(|_| Failure::Invalid)?;
    if !proof.client_id.ends_with(".apps.googleusercontent.com") {
        return Err(Failure::Invalid);
    }
    let client = OAuthClient {
        client_id: proof.client_id.clone(),
        client_secret: secret.map(str::to_owned),
    };
    let tokens = google
        .token(
            &client,
            vec![
                ("grant_type", "authorization_code"),
                ("code", code),
                ("code_verifier", &proof.verifier),
                ("redirect_uri", &proof.redirect),
            ],
        )
        .await
        .map_err(|_| Failure::ReauthenticationRequired)?;
    let refresh = tokens
        .refresh_token
        .filter(|s| !s.is_empty())
        .ok_or(Failure::ReauthenticationRequired)?;
    let target: Site =
        serde_json::from_value(serde_json::to_value(&proof.site).map_err(|_| Failure::Invalid)?)
            .map_err(|_| Failure::Invalid)?;
    let site = Hosting::manual(google, &tokens.access_token)
        .owned(&target)
        .await
        .map_err(|_| Failure::Invalid)?;
    if proof.actions.contains(&FirebaseAction::Delete) && site["type"] != "USER_SITE" {
        return Err(Failure::Invalid);
    }
    let value = json!({"client_id":proof.client_id,"client_secret":secret,"access_token":tokens.access_token,"refresh_token":refresh,"expires_at":time::OffsetDateTime::now_utc().unix_timestamp()+i64::try_from(tokens.expires_in.min(86400)).unwrap_or(0)});
    Ok(SecretValue::new(value.to_string()))
}
