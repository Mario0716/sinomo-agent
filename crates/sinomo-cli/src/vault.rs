use sinomo_runtime::{
    api::vault::{Item, ItemRef, OperatorCommand, Recipient, SecretValue},
    cli_registry::{
        CliCommandError, CliCommandHandler, CliCommandMatches, CliCommandPolicy, CliCommandSpec,
        CliParseError, CliPositionalSpec, CliValueSpec, DeclarativeCommandHandler,
    },
    core::Id,
    local::SinomoDataDir,
};
use std::collections::{BTreeMap, BTreeSet};

enum Command {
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
            CliCommandSpec::new("revoke", "revoke an existing use grant").with_positionals([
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
                operation: "provider.deepseek.chat".into(),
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
