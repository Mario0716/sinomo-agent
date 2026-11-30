use sinomo_runtime::{
    api::vault::{Item, ItemRef, OperatorCommand, Recipient, SecretValue},
    cli_registry::{
        CliCommandError, CliCommandHandler, CliOptionSpec, CliCommandMatches, CliCommandPolicy,
        CliCommandSpec, CliParseError, CliPositionalSpec, CliValueSpec, DeclarativeCommandHandler,
    },
    core::Id,
    local::SinomoDataDir,
};
use std::collections::{BTreeMap, BTreeSet};

enum Command {
    ModuleApproval {
        module: String,
        artifact: String,
        recipient: Option<String>,
        previous: Option<String>,
    },
    RevokeModule(String),
    CutoverLocal(bool, Vec<sinomo_runtime::api::vault::ProviderBinding>),
    Cutover(Vec<sinomo_runtime::api::vault::ProviderBinding>),
    PrepareProvider {
        provider: String,
        account: String,
        source: String,
    },
    RetireFile {
        provider: String,
        account: String,
        legacy: bool,
        reference: ItemRef,
    },
    Init,
    Enroll,
    Unlock,
    Lock,
    Identity,
    List,
    Status(ItemRef),
    Rotate(ItemRef),
    Edit(ItemRef, sinomo_runtime::api::vault::ItemEdit),
    Put(String, Vec<String>),
    Grant(ItemRef, sinomo_runtime::api::vault::UseGrant),
    Delete(ItemRef),
    Sync(ItemRef, Id),
}

pub(super) fn handler() -> impl CliCommandHandler {
    DeclarativeCommandHandler::new("vault", CliCommandPolicy::local_capable(), spec, parse, run)
}

fn positional(name: &str) -> CliPositionalSpec {
    CliPositionalSpec::required(CliValueSpec::new(name, name))
}
fn spec() -> CliCommandSpec {
    CliCommandSpec::new("vault", "manage encrypted cluster credentials on this node")
        .help_on_empty()
        .with_children([
            CliCommandSpec::new("approve-module","authorize an exact active module image to create private credentials").with_positionals([positional("module"),positional("artifact-hash")])
                .with_options([CliOptionSpec::value("--isolated-recipient","public key held by the isolated module recipient",CliValueSpec::new("recipient","AGE_PUBLIC_KEY")), CliOptionSpec::value("--replace","extend the existing owner namespace to this approved replacement",CliValueSpec::new("previous","PREVIOUS_HASH"))]),
            CliCommandSpec::new("revoke-module","withdraw this node's vault access from a module image").with_positionals([positional("module")]),
            CliCommandSpec::new("bind-provider-file","verify and bind a prepared file credential, then retire its unchanged source once every dependent account is bound")
                .with_positionals([positional("provider"),positional("account"),positional("file-or-legacy-file"),positional("reference")]),
            CliCommandSpec::new("cutover-local-providers","publish verified local bindings and retire the selected original document")
                .with_positionals([positional("current-or-legacy"),CliPositionalSpec::optional(CliValueSpec::new("binding","PROVIDER/ACCOUNT=HOLDER/VAULT_REFERENCE")).repeatable()]),
            CliCommandSpec::new("cutover-providers","publish verified account bindings and require vault-aware Raft writers permanently")
                .with_positionals([CliPositionalSpec::optional(CliValueSpec::new("binding","PROVIDER/ACCOUNT=HOLDER/VAULT_REFERENCE")).repeatable()]),
            CliCommandSpec::new(
                "prepare-provider",
                "import the selected retained credential and verify its vault copy",
            )
            .with_positionals([
                positional("provider"),
                positional("account"),
                positional("source"),
            ]),
            CliCommandSpec::new("init", "protect this node's vault with a local passphrase"),
            CliCommandSpec::new(
                "enroll",
                "approve this node to hold credentials for its current cluster",
            ),
            CliCommandSpec::new(
                "identity",
                "show this enrolled node's public recipient information",
            ),
            CliCommandSpec::new("unlock", "unlock the local replica for approved operations"),
            CliCommandSpec::new("lock", "lock the local replica"),
            CliCommandSpec::new(
                "status",
                "show the synchronization and lock state of each replica",
            )
            .with_positionals([positional("reference")]),
            CliCommandSpec::new(
                "put",
                "store a private item on the approved recipients; enter its value at the terminal",
            )
            .with_positionals([
                positional("label"),
                CliPositionalSpec::optional(CliValueSpec::new(
                    "recipient",
                    "public JSON from vault identity",
                ))
                .repeatable(),
            ]),
            CliCommandSpec::new(
                "list",
                "list the items on this replica and review their grants",
            ),
            CliCommandSpec::new("approve", "approve a node as a replica of this item")
                .with_positionals([positional("reference"), positional("recipient")]),
            CliCommandSpec::new(
                "remove-replica",
                "withdraw a replica and rotate the item encryption key",
            )
            .with_positionals([positional("reference"), positional("node")]),
            CliCommandSpec::new("rename", "edit the item label")
                .with_positionals([positional("reference"), positional("label")]),
            CliCommandSpec::new("rotate", "replace the value from a protected terminal")
                .with_positionals([positional("reference")]),
            CliCommandSpec::new("revoke", "revoke an existing use grant")
                .with_options([CliOptionSpec::value(
                    "--operation",
                    "operation to authorize",
                    CliValueSpec::new("operation", "e.g. provider.openai.chat"),
                )])
                .with_positionals([
                    positional("reference"),
                    positional("source-node"),
                    positional("member-key"),
                    positional("workload"),
                    positional("endpoint"),
                ]),
            CliCommandSpec::new(
                "grant",
                "approve an ongoing DeepSeek completion for a workload at the exact HTTPS endpoint",
            )
            .with_options([CliOptionSpec::value(
                "--operation",
                "operation to authorize",
                CliValueSpec::new("operation", "e.g. provider.openai.chat"),
            )])
            .with_positionals([
                positional("reference"),
                positional("source-node"),
                positional("member-key"),
                positional("workload"),
                positional("endpoint"),
            ]),
            CliCommandSpec::new("delete", "revoke an item and remove its local ciphertext")
                .with_positionals([positional("reference")]),
            CliCommandSpec::new("sync", "synchronize an approved replica")
                .with_positionals([positional("reference"), positional("node")]),
        ])
}
fn parse(m: &CliCommandMatches) -> Result<Command, CliParseError> {
    let invalid = || CliParseError::Parse {
        detail: "invalid vault command or reference".into(),
    };
    let args = m.positionals();
    let reference = || ItemRef::parse(args.first().ok_or_else(invalid)?).ok_or_else(invalid);
    Ok(match m.command_name() {
        "approve-module" => Command::ModuleApproval {
            module: args.first().cloned().ok_or_else(invalid)?,
            artifact: args.get(1).cloned().ok_or_else(invalid)?,
            recipient: m.value("--isolated-recipient").map(str::to_owned),
            previous: m.value("--replace").map(str::to_owned),
        },
        "revoke-module" => Command::RevokeModule(args.first().cloned().ok_or_else(invalid)?),
        "cutover-providers" | "cutover-local-providers" => {
            let (local, values) = if m.command_name() == "cutover-local-providers" {
                (
                    Some(match args.first().map(String::as_str) {
                        Some("current") => false,
                        Some("legacy") => true,
                        _ => return Err(invalid()),
                    }),
                    &args[1..],
                )
            } else {
                (None, &args[..])
            };
            let bindings = values
                .iter()
                .map(|arg| {
                    let (account, target) = arg.split_once('=').ok_or_else(invalid)?;
                    let (provider, account) = account.split_once('/').ok_or_else(invalid)?;
                    let (holder, reference) = target.split_once('/').ok_or_else(invalid)?;
                    Ok(sinomo_runtime::api::vault::ProviderBinding {
                        provider: provider.into(),
                        account: account.into(),
                        holder: holder.parse().map_err(|_| invalid())?,
                        reference: ItemRef::parse(reference).ok_or_else(invalid)?,
                    })
                })
                .collect::<Result<_, CliParseError>>()?;
            match local {
                Some(legacy) => Command::CutoverLocal(legacy, bindings),
                None => Command::Cutover(bindings),
            }
        }
        "prepare-provider" => Command::PrepareProvider {
            provider: if sinomo_runtime::api::vault::ApiKeyProvider::from_id(&args[0]).is_some()
                || sinomo_runtime::api::vault::RenewalProtocol::from_provider(&args[0]).is_some()
            {
                args[0].clone()
            } else {
                return Err(invalid());
            },
            account: args[1].clone(),
            source: match args[2].as_str() {
                "account" | "local-account" | "legacy-account" | "file" | "legacy-file"
                | "environment" => args[2].clone(),
                _ => {
                    return Err(CliParseError::Parse {
                        detail: "select account, file, legacy-file, or environment".into(),
                    });
                }
            },
        },
        "init" => Command::Init,
        "enroll" => Command::Enroll,
        "unlock" => Command::Unlock,
        "lock" => Command::Lock,
        "identity" => Command::Identity,
        "put" => Command::Put(
            args.first().ok_or_else(invalid)?.clone(),
            args[1..].to_vec(),
        ),
        "list" => Command::List,
        "status" => Command::Status(reference()?),
        "rotate" => Command::Rotate(reference()?),
        "rename" => Command::Edit(
            reference()?,
            sinomo_runtime::api::vault::ItemEdit::Rename(args[1].clone()),
        ),
        "remove-replica" => Command::Edit(
            reference()?,
            sinomo_runtime::api::vault::ItemEdit::Remove {
                node: args[1].parse().map_err(|_| invalid())?,
            },
        ),
        "approve" => {
            let (node, recipient) = serde_json::from_str(&args[1]).map_err(|_| invalid())?;
            Command::Edit(
                reference()?,
                sinomo_runtime::api::vault::ItemEdit::Approve { node, recipient },
            )
        }
        "revoke" | "grant" => {
            let grant = sinomo_runtime::api::vault::UseGrant {
                source_node: args[1].parse().map_err(|_| invalid())?,
                source_member_key: args[2].clone(),
                workload: args[3].clone(),
                destination: args[4].clone(),
                operation: m
                    .value("--operation")
                    .unwrap_or("provider.deepseek.chat")
                    .into(),
            };
            if m.command_name() == "grant" {
                Command::Grant(reference()?, grant)
            } else {
                Command::Edit(
                    reference()?,
                    sinomo_runtime::api::vault::ItemEdit::Revoke(grant),
                )
            }
        }
        "delete" => Command::Delete(reference()?),
        "sync" => Command::Sync(
            reference()?,
            args.get(1)
                .ok_or_else(invalid)?
                .parse()
                .map_err(|_| invalid())?,
        ),
        _ => return Err(invalid()),
    })
}

pub(super) fn prompt(message: &str) -> Result<SecretValue, CliCommandError> {
    rpassword::prompt_password(message)
        .map(SecretValue::new)
        .map_err(|_| CliCommandError::new("a protected terminal is required"))
}

fn run(command: Command) -> Result<(), CliCommandError> {
    let data =
        SinomoDataDir::from_env_or_home().map_err(|e| CliCommandError::new(e.to_string()))?;
    if !sinomo_client::vault::private_entry_available(&data) {
        return Err(CliCommandError::new(
            "Manage credentials from a node without administrator-equivalent agent access.",
        ));
    }
    let passphrase = prompt("Vault passphrase: ")?;
    if matches!(command, Command::Init) {
        let confirmation = prompt("Confirm vault passphrase: ")?;
        if passphrase.expose_secret() != confirmation.expose_secret() {
            return Err(CliCommandError::new("passphrases differ"));
        }
        sinomo_runtime::vault::ReplicaStore::new(&data)
            .initialize(passphrase.expose_secret().as_bytes())
            .map_err(|e| CliCommandError::new(e.to_string()))?;
        println!("Vault initialized.");
        return Ok(());
    }
    let action = match command {
        Command::RetireFile {
            provider,
            account,
            legacy,
            reference,
        } => {
            let retired = sinomo_lm::vault::files::bind_and_retire(
                &data,
                &provider,
                legacy,
                &reference,
                |expected| {
                    sinomo_client::vault::manage(
                        &data,
                        passphrase,
                        OperatorCommand::BindRetainedProvider {
                            provider: provider.clone(),
                            account,
                            reference: reference.clone(),
                            legacy,
                            expected,
                        },
                    )
                    .map(|r| r.may_retire_source)
                },
            )
            .map_err(CliCommandError::new)?;
            println!(
                "{}",
                if retired {
                    "Provider binding published and selected source retired."
                } else {
                    "Binding published. Other accounts still require the retained source."
                }
            );
            return Ok(());
        }
        Command::ModuleApproval {
            module,
            artifact,
            recipient,
            previous,
        } => OperatorCommand::ApproveModule {
            module,
            artifact,
            recipient,
            previous,
        },
        Command::RevokeModule(module) => OperatorCommand::RevokeModule { module },
        Command::PrepareProvider {
            provider,
            account,
            source,
        } => prepare_provider(&data, &passphrase, provider, &account, &source)?,
        Command::CutoverLocal(legacy, bindings) => {
            OperatorCommand::CutoverLocalProviders { legacy, bindings }
        }
        Command::Cutover(bindings) => OperatorCommand::CutoverProviders { bindings },
        Command::Init => unreachable!(),
        Command::Enroll => OperatorCommand::Enroll,
        Command::Unlock => OperatorCommand::Unlock,
        Command::Lock => OperatorCommand::Lock,
        Command::Identity => OperatorCommand::Identity,
        Command::List => OperatorCommand::List,
        Command::Status(reference) => OperatorCommand::PlacementStatus { reference },
        Command::Rotate(reference) => OperatorCommand::Edit {
            reference,
            change: sinomo_runtime::api::vault::ItemEdit::Rotate(prompt("New private value: ")?),
        },
        Command::Edit(reference, change) => OperatorCommand::Edit { reference, change },
        Command::Grant(reference, grant) => OperatorCommand::Grant { reference, grant },
        Command::Delete(reference) => OperatorCommand::Delete { reference },
        Command::Sync(reference, target) => OperatorCommand::Sync { reference, target },
        Command::Put(label, recipients) => {
            let mut approved = BTreeMap::new();
            for encoded in recipients {
                let (node, recipient): (Id, Recipient) =
                    serde_json::from_str(&encoded).map_err(|_| {
                        CliCommandError::new("expected a public recipient from vault identity")
                    })?;
                if approved.insert(node, recipient).is_some() {
                    return Err(CliCommandError::new("duplicate recipient node"));
                }
            }
            let value = prompt("Private value: ")?;
            OperatorCommand::Create {
                item: Item {
                    module_owner: None,
                    renewal: None,
                    label,
                    value,
                    grants: BTreeSet::new(),
                },
                recipients: approved,
            }
        }
    };
    let list = matches!(action, OperatorCommand::List);
    let reply =
        sinomo_client::vault::manage(&data, passphrase, action).map_err(CliCommandError::new)?;
    if !reply.replicas.is_empty() {
        for (node, status) in reply.replicas {
            println!(
                "{node} {}",
                match status {
                    sinomo_runtime::api::vault::ReplicaState::Current(_) => "current",
                    sinomo_runtime::api::vault::ReplicaState::Pending => "pending",
                    sinomo_runtime::api::vault::ReplicaState::Locked => "locked",
                    sinomo_runtime::api::vault::ReplicaState::Unavailable => "unavailable",
                }
            );
        }
    } else if list {
        println!(
            "{}",
            serde_json::to_string_pretty(&reply.items)
                .map_err(|_| CliCommandError::new("invalid vault item list"))?
        );
    } else if let Some(reference) = reply.reference {
        println!("{}", reference.encode());
    } else if let (Some(node), Some(recipient)) = (reply.node, reply.recipient) {
        println!(
            "{}",
            serde_json::to_string(&(node, recipient))
                .map_err(|_| CliCommandError::new("invalid vault recipient"))?
        );
    }
    Ok(())
}

fn prepare_provider(
    data: &SinomoDataDir,
    passphrase: &SecretValue,
    provider: String,
    account: &str,
    source: &str,
) -> Result<OperatorCommand, CliCommandError> {
    use sinomo_runtime::api::vault::{ProviderImportLocation, ProviderImportSource};
    let fail = |e: super::CliError| CliCommandError::new(e.to_string());
    let config = if matches!(source, "local-account" | "legacy-account") {
        let path = if source == "legacy-account" {
            data.root().join("config/models.json")
        } else {
            sinomo_lm::model_config_definition()
                .map_err(|e| CliCommandError::new(e.to_string()))?
                .local_path(data)
        };
        let raw = sinomo_runtime::core::storage::durable_file::read_optional_object_file_bytes(
            &path,
            16 * 1024 * 1024,
        )
        .map_err(|_| CliCommandError::new("Cannot inspect retained account settings."))?
        .ok_or_else(|| CliCommandError::new("No retained account settings."))?;
        let v: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|_| CliCommandError::new("Invalid retained account settings."))?;
        serde_json::from_value(if v.get("key").is_some() {
            v.get("value")
                .cloned()
                .ok_or_else(|| CliCommandError::new("Invalid retained configuration"))?
        } else {
            v
        })
        .map_err(|_| CliCommandError::new("Invalid retained accounts."))?
    } else {
        super::load_model_config_for_node(data).map_err(fail)?.0
    };
    let account_name = sinomo_lm::normalize_provider_account_name(Some(account));
    let existing = config
        .accounts
        .iter()
        .find(|a| a.provider == provider.as_str() && a.account == account_name);
    if existing.is_some_and(|a| a.credential_ref.is_some()) {
        return Err(CliCommandError::new("account already has a vault binding"));
    }
    let (value, location) = match source {
        "account" | "local-account" | "legacy-account" => {
            let key = existing
                .and_then(|a| a.api_key.as_ref())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| CliCommandError::new("account has no retained inline credential"))?;
            let location = if source == "account" && super::model_config_uses_cluster(data) {
                ProviderImportLocation::ClusterAccount
            } else if source == "legacy-account" {
                ProviderImportLocation::LegacyLocalAccount
            } else {
                ProviderImportLocation::LocalAccount
            };
            (SecretValue::new(key.clone()), location)
        }
        "environment" => {
            let (key, _) =
                sinomo_lm::provider_api_key_from_env(provider.as_str()).ok_or_else(|| {
                    CliCommandError::new(
                        "No credential is set in this provider's supported environment variables.",
                    )
                })?;
            (SecretValue::new(key), ProviderImportLocation::Environment)
        }
        "file" | "legacy-file" => {
            let legacy = source == "legacy-file";
            let key =
                sinomo_lm::vault::files::read_selected(data, &provider, legacy).map_err(|_| {
                    CliCommandError::new("selected provider file has no readable credential")
                })?;
            (
                key,
                if legacy {
                    ProviderImportLocation::LegacyCredentialFile
                } else {
                    ProviderImportLocation::CredentialFile
                },
            )
        }
        _ => return Err(CliCommandError::new("invalid import source")),
    };
    let identity = sinomo_client::vault::manage(
        data,
        SecretValue::new(passphrase.expose_secret().to_owned()),
        OperatorCommand::Identity,
    )
    .map_err(CliCommandError::new)?;
    let node = identity
        .node
        .ok_or_else(|| CliCommandError::new("enroll the local vault first"))?;
    let recipient = identity
        .recipient
        .ok_or_else(|| CliCommandError::new("missing enrolled key"))?;
    let model = sinomo_lm::effective_model_name(
        &provider,
        existing
            .and_then(|a| a.default_model.as_deref())
            .unwrap_or(sinomo_lm::PROVIDER_DEFAULT_MODEL),
    );
    let renewal = sinomo_runtime::api::vault::RenewalProtocol::from_provider(&provider);
    let grants = if let Some(p) = renewal {
        let base = existing
            .and_then(|a| a.api_base_url.clone())
            .map(Ok)
            .unwrap_or_else(|| sinomo_lm::vault::oauth_base(p))
            .map_err(|_| CliCommandError::new("Unsupported OAuth issuer."))?;
        sinomo_runtime::api::vault::provider_use_grants(
            &node,
            &recipient.member_key,
            sinomo_lm::vault::oauth_grants(p, &base, &model),
        )
    } else {
        let p = sinomo_runtime::api::vault::ApiKeyProvider::from_id(&provider)
            .ok_or_else(|| CliCommandError::new("Unsupported provider."))?;
        let base = existing
            .and_then(|a| a.api_base_url.clone())
            .unwrap_or_else(|| sinomo_lm::vault::api_key_provider_base(p));
        sinomo_lm::vault::account_grants(p, &base, &model, &node, &recipient.member_key)
    };
    Ok(OperatorCommand::ImportProvider {
        source: ProviderImportSource {
            provider: provider.as_str().into(),
            account: account_name.clone(),
            location,
        },
        item: Item {
            module_owner: None,
            renewal,
            label: format!("{} {account_name}", provider.as_str()),
            value,
            grants,
        },
        recipients: [(node, recipient)].into(),
    })
}
