//! The writer compatibility boundary for the one-way provider credential cutover.
use crate::internal::*;

pub const VAULT_WRITER_FLOOR_KEY: &str = "/cluster/config/vault-writer-floor";
pub const PROVIDER_CONFIG_KEY: &str = "/config/lm/providers";

/// Explicitly advertised by newer Raft senders. A missing wire field denotes a legacy writer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RaftWriterProtocol {
    Legacy,
    #[default]
    VaultV1,
    /// The sender has crossed the durable floor. Legacy peers cannot decode its required term.
    VaultV1Required,
}

impl RaftWriterProtocol {
    pub(crate) fn legacy() -> Self {
        Self::Legacy
    }
}

pub(crate) fn invalid_writer_request(detail: &str) -> KvError {
    KvError::InvalidRaftConfigTransition {
        detail: detail.to_owned(),
    }
}

pub fn vault_cutover_transaction(
    raft_configuration: &KvEntry,
    source: Option<&KvEntry>,
    clean_document: Vec<u8>,
    witnessed: Vec<KvCompare>,
) -> Result<KvTxn, KvError> {
    if raft_configuration.key != cluster_kv_raft_config_key()
        || source.is_some_and(|e| e.key != PROVIDER_CONFIG_KEY)
    {
        return Err(invalid_writer_request(
            "unexpected vault cutover source identity",
        ));
    }
    validate_provider_document(&clean_document)?;
    let mut compares = vec![
        KvCompare::VaultWriterFloorMissing {
            attestations: vec![],
        },
        KvCompare::ModifyRevisionEquals {
            key: raft_configuration.key.clone(),
            revision: raft_configuration.modify_revision,
        },
        source
            .map(|e| KvCompare::ModifyRevisionEquals {
                key: e.key.clone(),
                revision: e.modify_revision,
            })
            .unwrap_or_else(|| KvCompare::Missing {
                key: PROVIDER_CONFIG_KEY.into(),
            }),
    ];
    compares.extend(witnessed);
    let txn = KvTxn {
        compares,
        success: vec![
            KvOp::Put {
                key: PROVIDER_CONFIG_KEY.into(),
                value: clean_document,
                lease_id: None,
            },
            KvOp::put_serde(VAULT_WRITER_FLOOR_KEY, &RaftWriterProtocol::VaultV1, None)?,
        ],
        failure: vec![],
    };
    validate_cutover(&txn)?;
    Ok(txn)
}

fn validate_provider_document(bytes: &[u8]) -> Result<(), KvError> {
    #[derive(Deserialize)]
    struct Document {
        key: String,
        value: Accounts,
    }
    #[derive(Deserialize)]
    struct Accounts {
        #[serde(default)]
        accounts: Vec<Account>,
    }
    #[derive(Deserialize)]
    struct Account {
        api_key: Option<serde::de::IgnoredAny>,
    }
    let document: Document = decode_kv_value(bytes)
        .map_err(|_| invalid_writer_request("expected a provider configuration document"))?;
    if document.key != "lm.providers" || document.value.accounts.iter().any(|a| a.api_key.is_some())
    {
        return Err(invalid_writer_request(
            "provider configuration must contain vault references in place of inline credentials",
        ));
    }
    Ok(())
}

pub(crate) fn requests_writer_floor(command: &KvCommand) -> bool {
    matches!(command,KvCommand::Txn(txn) if txn.compares.iter().any(|c|matches!(c,KvCompare::VaultWriterFloorMissing { .. })))
}

pub(crate) fn snapshot_has_writer_floor(snapshot: &KvSnapshot) -> bool {
    snapshot
        .entries
        .iter()
        .any(|e| e.key == VAULT_WRITER_FLOOR_KEY)
}

fn validate_cutover(txn: &KvTxn) -> Result<(), KvError> {
    let valid = matches!(txn.compares.as_slice(),[
        KvCompare::VaultWriterFloorMissing { .. }, KvCompare::ModifyRevisionEquals{key:config,..}, source, rest @ ..
    ] if config==&cluster_kv_raft_config_key() && source.key()==PROVIDER_CONFIG_KEY
        && matches!(source,KvCompare::Missing{..}|KvCompare::ModifyRevisionEquals{..})
        && rest.iter().all(|c|matches!(c,KvCompare::ModifyRevisionEquals{key,..} if key.starts_with("/vault/items/") || key.starts_with("/cluster/members/"))));
    if valid
        && txn.failure.is_empty()
        && let [
            KvOp::Put {
                key: source,
                value: document,
                lease_id: None,
            },
            KvOp::Put {
                key: marker,
                value: floor,
                lease_id: None,
            },
        ] = txn.success.as_slice()
        && source == PROVIDER_CONFIG_KEY
        && marker == VAULT_WRITER_FLOOR_KEY
        && decode_kv_value::<RaftWriterProtocol>(floor).ok() == Some(RaftWriterProtocol::VaultV1)
    {
        return validate_provider_document(document);
    }
    Err(invalid_writer_request(
        "invalid vault writer cutover transaction",
    ))
}

/// Run before admitting new bytes to a writer's WAL. Historical replay uses the
/// original accepted log and cannot re-submit its credentials.
pub(crate) fn validate_writer_op(op: &KvOp, sealed: bool) -> Result<(), KvError> {
    match op {
        KvOp::Put { key, .. } | KvOp::Delete { key } if key == VAULT_WRITER_FLOOR_KEY => Err(
            invalid_writer_request("the vault writer floor is irreversible"),
        ),
        KvOp::DeletePrefix { prefix } if sealed && VAULT_WRITER_FLOOR_KEY.starts_with(prefix) => {
            Err(invalid_writer_request(
                "prefix deletion covers the vault writer floor",
            ))
        }
        KvOp::Put { key, value, .. } if sealed && key == PROVIDER_CONFIG_KEY => {
            validate_provider_document(value)
        }
        _ => Ok(()),
    }
}

pub(crate) fn validate_writer_txn(txn: &KvTxn, sealed: bool) -> Result<(), KvError> {
    if txn
        .compares
        .iter()
        .any(|c| matches!(c, KvCompare::VaultWriterFloorMissing { .. }))
    {
        return validate_cutover(txn);
    }
    if sealed {
        for compare in &txn.compares {
            if let KvCompare::ValueEquals { key, value } = compare
                && key == PROVIDER_CONFIG_KEY
            {
                validate_provider_document(value)?;
            }
        }
    }
    txn.success
        .iter()
        .chain(&txn.failure)
        .try_for_each(|op| validate_writer_op(op, sealed))
}

pub(crate) fn validate_writer_command(command: &KvCommand, sealed: bool) -> Result<(), KvError> {
    match command {
        KvCommand::Barrier => Ok(()),
        KvCommand::Op(op) => validate_writer_op(op, sealed),
        KvCommand::Txn(txn) => validate_writer_txn(txn, sealed),
    }
}

pub(crate) fn validate_writer_snapshot(snapshot: &KvSnapshot) -> Result<bool, KvError> {
    let Some(marker) = snapshot
        .entries
        .iter()
        .find(|e| e.key == VAULT_WRITER_FLOOR_KEY)
    else {
        return Ok(false);
    };
    if marker.lease_id.is_some()
        || marker.decode::<RaftWriterProtocol>()? != RaftWriterProtocol::VaultV1
    {
        return Err(invalid_writer_request(
            "invalid vault writer floor in snapshot",
        ));
    }
    if let Some(config) = snapshot
        .entries
        .iter()
        .find(|e| e.key == PROVIDER_CONFIG_KEY)
    {
        validate_provider_document(&config.value)?;
    }
    Ok(true)
}

impl Serialize for RaftSnapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut record = serializer.serialize_struct("RaftSnapshot", 3)?;
        record.serialize_field("last_included_index", &self.last_included_index)?;
        record.serialize_field("last_included_term", &self.last_included_term)?;
        let key = if snapshot_has_writer_floor(&self.kv) {
            "vault_writer_v1_kv"
        } else {
            "kv"
        };
        record.serialize_field(key, &self.kv)?;
        record.end()
    }
}

impl RaftWriterProtocol {
    fn term_field(self) -> &'static str {
        match self {
            Self::VaultV1Required => "vault_writer_v1_term",
            _ => "term",
        }
    }
}

impl Serialize for RaftRequestVoteRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = serializer.serialize_struct("RaftRequestVoteRequest", 5)?;
        out.serialize_field("writer_protocol", &self.writer_protocol)?;
        out.serialize_field(self.writer_protocol.term_field(), &self.term)?;
        out.serialize_field("candidate_id", &self.candidate_id)?;
        out.serialize_field("last_log_index", &self.last_log_index)?;
        out.serialize_field("last_log_term", &self.last_log_term)?;
        out.end()
    }
}
impl Serialize for RaftAppendEntriesRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = serializer.serialize_struct(
            "RaftAppendEntriesRequest",
            6 + usize::from(!self.entries.is_empty()),
        )?;
        out.serialize_field("writer_protocol", &self.writer_protocol)?;
        out.serialize_field(self.writer_protocol.term_field(), &self.term)?;
        out.serialize_field("leader_id", &self.leader_id)?;
        out.serialize_field("prev_log_index", &self.prev_log_index)?;
        out.serialize_field("prev_log_term", &self.prev_log_term)?;
        if !self.entries.is_empty() {
            out.serialize_field("entries", &self.entries)?;
        }
        out.serialize_field("leader_commit", &self.leader_commit)?;
        out.end()
    }
}

/// Confirmation of one exact proposal by a configured vault-aware voter.
#[derive(Clone, Serialize, Deserialize)]
pub struct VaultVoterAttestation {
    pub voter: NodeId,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
}

pub fn vault_cutover_digest(cluster: &Id, txn: &KvTxn) -> Result<[u8; 32], KvError> {
    validate_cutover(txn)?;
    #[derive(Serialize)]
    struct Intent<'a> {
        cluster: &'a Id,
        compares: &'a [KvCompare],
        publication: &'a [KvOp],
    }
    let bytes = encode_kv_value(&Intent {
        cluster,
        compares: &txn.compares[1..],
        publication: &txn.success,
    })?;
    Ok(blake3::derive_key("sinomo.vault.voter-cutover.v1", &bytes))
}

pub fn vault_voter_signing_message(digest: &[u8; 32]) -> Vec<u8> {
    [b"sinomo.vault.cutover-attestation.v1\0".as_slice(), digest].concat()
}

pub fn attach_vault_voter_attestations(
    txn: &mut KvTxn,
    proofs: Vec<VaultVoterAttestation>,
) -> Result<(), KvError> {
    let Some(KvCompare::VaultWriterFloorMissing { attestations }) = txn.compares.first_mut() else {
        return Err(invalid_writer_request("not a vault cutover"));
    };
    *attestations = encode_kv_value(&proofs)?;
    Ok(())
}

/// Check new proposals at the leader, before the irreversible disk-format change.
/// Previously chosen WAL records can still be replayed by the state machine.
pub(crate) fn validate_cutover_admission(
    store: &InProcessKvStore,
    command: &KvCommand,
) -> Result<(), KvError> {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    if !requests_writer_floor(command) {
        return Ok(());
    }
    let KvCommand::Txn(txn) = command else {
        unreachable!()
    };
    validate_cutover(txn)?;
    let reject = || invalid_writer_request("current Raft voters must attest to this vault cutover");
    let Some(KvCompare::VaultWriterFloorMissing { attestations }) = txn.compares.first() else {
        return Err(reject());
    };
    let config = store
        .get(&cluster_kv_raft_config_key())
        .ok_or_else(reject)?;
    let voted: ClusterKvRaftConfigRecord = config.decode()?;
    for compare in &txn.compares {
        let current = store.get(compare.key());
        let matches = match compare {
            KvCompare::VaultWriterFloorMissing { .. } | KvCompare::Missing { .. } => {
                current.is_none()
            }
            KvCompare::ModifyRevisionEquals { revision, .. } => {
                current.is_some_and(|entry| entry.modify_revision == *revision)
            }
            _ => false,
        };
        if !matches {
            return Err(invalid_writer_request(
                "vault cutover witnesses changed before admission",
            ));
        }
    }
    let covered = |entry: &KvEntry| {
        txn.compares.iter().any(|cmp|matches!(cmp,KvCompare::ModifyRevisionEquals{key,revision} if key==&entry.key && *revision==entry.modify_revision))
    };
    if voted.voters.is_empty()
        || !covered(config)
        || attestations.is_empty()
        || attestations.len() > voted.voters.len().saturating_mul(256).saturating_add(256)
    {
        return Err(reject());
    }
    let proofs: Vec<VaultVoterAttestation> = decode_kv_value(attestations).map_err(|_| reject())?;
    if proofs.len() != voted.voters.len() || encode_kv_value(&proofs)? != *attestations {
        return Err(reject());
    }
    let digest = vault_cutover_digest(&voted.cluster_id, txn)?;
    let mut seen = std::collections::BTreeSet::new();
    for p in proofs {
        if !voted.voters.contains(&p.voter)
            || !seen.insert(p.voter.clone())
            || p.signature.len() != 64
        {
            return Err(reject());
        }
        let row = store
            .get(&sinomo_node::cluster_member_key(&p.voter))
            .ok_or_else(reject)?;
        let member: ClusterMemberRecord = row.decode()?;
        if !covered(row)
            || member.node_id != p.voter
            || member.cluster_id != voted.cluster_id
            || !member.state.is_authorized()
        {
            return Err(reject());
        }
        let key = URL_SAFE_NO_PAD
            .decode(member.node_public_key)
            .map_err(|_| reject())?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
            .verify(&vault_voter_signing_message(&digest), &p.signature)
            .map_err(|_| reject())?;
    }
    Ok(())
}
