//! Match a subscription by its provider-issued identity within a workspace.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::KeyPair;
use sinomo_core::kv::KvEntry;

pub(super) struct LoginIdentity {
    pub digest: Option<String>,
    label: String,
    workspace: Option<String>,
}

pub(super) fn identity(provider: &str, secret: &vault::SecretValue) -> Option<LoginIdentity> {
    let protocol = RenewalProtocol::from_provider(provider)?;
    let value: Value = serde_json::from_str(secret.expose_secret()).ok()?;
    let text = |value: &Value| optional_text(value.as_str()).map(str::to_owned);
    let (subject, label, workspace) = match protocol {
        RenewalProtocol::Codex => {
            let payload = value["id_token"].as_str()?.split('.').nth(1)?;
            let claims: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
            let auth = &claims["https://api.openai.com/auth"];
            let email = text(&claims["email"]);
            let subject = text(&auth["chatgpt_user_id"])
                .or_else(|| text(&claims["sub"]))
                .or_else(|| email.as_ref().map(|s| s.to_lowercase()))?;
            let workspace =
                text(&value["account_id"]).or_else(|| text(&auth["chatgpt_account_id"]));
            (subject.clone(), email.unwrap_or(subject), workspace)
        }
        RenewalProtocol::Claude => {
            let account = &value["account"];
            let id = text(&account["uuid"])?;
            (
                id.clone(),
                text(&account["email_address"]).unwrap_or(id),
                None,
            )
        }
        RenewalProtocol::GitHubCopilot => {
            let id = value["github_user_id"].as_u64()?.to_string();
            (id.clone(), text(&value["github_login"]).unwrap_or(id), None)
        }
        RenewalProtocol::GoogleCloud => return None,
    };
    // Without a Codex workspace ID the same user may be signing into a different workspace.
    let digest = if protocol == RenewalProtocol::Codex && workspace.is_none() {
        None
    } else {
        let key = serde_json::to_vec(&(provider, subject, &workspace)).ok()?;
        Some(blake3::hash(&key).to_hex().to_string())
    };
    Some(LoginIdentity {
        digest,
        label,
        workspace,
    })
}

type OwnedSubscription = (ItemRef, KvEntry, crate::Revision, Item);

impl VaultService {
    pub(super) async fn resolve_provider_login(
        &self,
        cluster: &dyn ClusterAccess,
        store: &ReplicaStore,
        doc: &Value,
        target: &mut ProviderAccountTarget,
        login: Option<&LoginIdentity>,
    ) -> Result<Option<OwnedSubscription>> {
        if login.is_none() && !target.account.is_empty() {
            return Ok(None);
        }
        let (cluster_id, node) = self.local_ids()?;
        let signer = store.signer()?;
        let mut names = std::collections::BTreeSet::new();
        for row in doc["value"]["accounts"].as_array().into_iter().flatten() {
            let (provider, name) = cutover::account_identity(row)?;
            if provider != target.provider {
                continue;
            }
            names.insert(name.clone());
            let Some(digest) = login.and_then(|l| l.digest.as_deref()) else {
                continue;
            };
            let hint = row["login_identity"].as_str();
            if hint.is_some_and(|hint| hint != digest) {
                continue;
            }
            let Some(reference) = row["credential_ref"].as_str().and_then(ItemRef::parse) else {
                continue;
            };
            let owned = if signer.public_key().as_ref() == reference.owner_key {
                // Read the original encrypted login as well as pre-identity account rows.
                // An editable configuration hint alone cannot authorize rotating a vault item.
                let (head, rev) =
                    match authority::resolve(cluster, &cluster_id, &reference, &node, None).await {
                        Ok(resolved) => resolved,
                        Err(Error::Denied) => continue,
                        Err(error) => return Err(error),
                    };
                let item = store.item(&node, &rev)?;
                if item.module_owner.is_some()
                    || item.record.is_some()
                    || item.renewal != RenewalProtocol::from_provider(&provider)
                    || !identity(&provider, &item.value)
                        .is_some_and(|prior| prior.digest.as_deref() == Some(digest))
                {
                    continue;
                }
                Some((reference.clone(), head, rev, item))
            } else if hint == Some(digest) {
                // A remote owner retains custody of its original item. Bind the new local credential.
                None
            } else {
                continue;
            };
            match &target.expected {
                AccountExpectation::Existing {
                    reference: expected,
                } => {
                    if target.account != name
                        || expected.as_deref() != row["credential_ref"].as_str()
                    {
                        return Err(Error::BindingChanged);
                    }
                }
                AccountExpectation::New => {
                    if optional_text(row["api_base_url"].as_str())
                        != optional_text(target.base.as_deref())
                    {
                        return Err(Error::BindingChanged);
                    }
                    target.account = name;
                    target.model = row["default_model"].as_str().map(str::to_owned);
                    target.expected = AccountExpectation::Existing {
                        reference: Some(reference.encode()),
                    };
                }
            }
            return Ok(owned);
        }
        if target.account.is_empty() {
            let label = login.map_or(target.provider.as_str(), |login| &login.label);
            let mut name = label.to_owned();
            if names.contains(&name)
                && let Some(workspace) = login.and_then(|l| l.workspace.as_deref())
            {
                name = format!("{label} ({workspace})");
            }
            target.account =
                sinomo_api::lm::unused_provider_account_name(&name, |n| names.contains(n));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{renewal::tests::Authority, test_nodes::node};

    #[tokio::test]
    async fn codex_sign_in_rotates_one_credential_per_user_and_workspace() {
        let db = std::sync::Arc::new(Authority::default());
        let cluster = sinomo_core::Id::generate();
        let owner = node(db.clone(), &cluster);
        let connect = |subject: &str, workspace: &str, token: &str, label: &str| {
            let claims = json!({"sub": subject, "email": "user@example.test"});
            let jwt = format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
            owner.service.connect_provider(
                db.as_ref(),
                &owner.store,
                &owner.local,
                ProviderAccountTarget {
                    provider: "codex".into(),
                    account: label.into(),
                    base: None,
                    model: None,
                    openrouter_upstreams: String::new(),
                    expected: AccountExpectation::New,
                },
                ProviderCredential::New(vault::SecretValue::new(
                    json!({
                        "id_token": jwt, "account_id": workspace, "access_token": token
                    })
                    .to_string(),
                )),
                vec![(
                    "provider.codex.chat".into(),
                    "https://fixture.test/responses".into(),
                )],
            )
        };
        let (work, name) = connect("user", "work", "first", "").await.unwrap();
        assert_eq!(name, "user@example.test");
        let (personal, personal_name) = connect("user", "personal", "second", "").await.unwrap();
        assert_ne!(personal, work);
        assert_eq!(personal_name, "user@example.test (personal)");
        let (other_user, _) = connect("colleague", "work", "third", "colleague")
            .await
            .unwrap();
        assert_ne!(other_user, work);
        // A retained account has the identity in its private token but no public lookup hint.
        let source = db.kv_get_authoritative_async(PROVIDERS).await.unwrap().value;
        let mut legacy = cutover::document(source.as_ref()).unwrap();
        legacy["value"]["accounts"][0].as_object_mut().unwrap().remove("login_identity");
        db.0.lock().unwrap().put_serde(PROVIDERS, &legacy, None).unwrap();
        assert_eq!(
            connect("user", "work", "replacement", "another alias")
                .await
                .unwrap(),
            (work.clone(), name)
        );
        assert_eq!(
            connect("colleague", "work", "fourth", "").await.unwrap().1,
            "colleague"
        );
        let (head, revision) = authority::resolve(db.as_ref(), &cluster, &work, &owner.node, None)
            .await
            .unwrap();
        let (_, token) = owner
            .service
            .effective_token(
                db.as_ref(),
                &work,
                &owner.node,
                &head,
                &revision,
                Some(&owner.store),
            )
            .await
            .unwrap();
        let saved: Value = serde_json::from_str(token.expose_secret()).unwrap();
        assert_eq!(saved["access_token"], "replacement");
        let source = db
            .kv_get_authoritative_async(PROVIDERS)
            .await
            .unwrap()
            .value;
        let doc = cutover::document(source.as_ref()).unwrap();
        assert_eq!(doc["value"]["accounts"].as_array().unwrap().len(), 3);
        assert!(!doc.to_string().contains("replacement"));
    }
}
