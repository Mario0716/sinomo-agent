//! The primary's side of the single-round replicated write commit.
//!
//! Whoever commits a prepared content write first re-establishes its commit
//! point: every required member's acknowledgement, which is also that
//! member's content confirmation when the change names it a holder, this
//! node's own holding checked locally, and a confirmation from each named
//! holder outside the required members. The node that prepared the change
//! stored the content before it prepared, so the change itself is the
//! evidence of that node's holding and it is never asked.

use sinomo_core::node::NodeId;
use std::collections::BTreeSet;

use crate::single_round::DfsPreparedWriteHolders;
use crate::*;

/// What committing one prepared content write needs from its named holders
/// during one authority round.
#[derive(Debug)]
pub(crate) struct DfsHolderRound {
    pub(crate) write: DfsPreparedWriteHolders,
    /// The write's bytes, read once from this node's content store when a
    /// holder needs them and they fit one message. `Some(None)` after a read
    /// that found nothing to send.
    content: Option<Option<bytes::Bytes>>,
    content_size_bytes: Option<u64>,
    /// The write is new and no other holder has its content: every named
    /// holder gets the content with its first message. Otherwise a holder is
    /// asked first and sent the content only when it answers that it lacks it.
    pub(crate) carry_content: bool,
    /// Named holders outside the required members that have yet to confirm.
    pub(crate) outside: BTreeSet<NodeId>,
    /// Named holders known to hold the content: those that held it before
    /// the change named them, this node only after its local check, and
    /// holders whose own answer confirmed it.
    pub(crate) confirmed: BTreeSet<NodeId>,
    /// The stage command each outside holder is sent, without content.
    stage_template: Option<DfsStageBlobCommand>,
    /// The receipt-slot generation the change seals for each named holder.
    receipt_generations: std::collections::BTreeMap<NodeId, u64>,
}

impl DfsHolderRound {
    /// Named holders that are required members: their acknowledgement is
    /// their confirmation.
    pub(crate) fn names_member(&self, node_id: &NodeId) -> bool {
        self.write.holders.contains(node_id)
    }

    /// The named holders that have not confirmed once `acknowledged`
    /// members have answered. A member's acknowledgement is its confirmation.
    pub(crate) fn unconfirmed(&self, acknowledged: &BTreeSet<NodeId>) -> Vec<NodeId> {
        self.write
            .holders
            .iter()
            .filter(|holder| !self.confirmed.contains(*holder) && !acknowledged.contains(*holder))
            .cloned()
            .collect()
    }

    /// Whether W named holders have confirmed once `acknowledged` members
    /// have answered.
    pub(crate) fn reaches_w(&self, acknowledged: &BTreeSet<NodeId>) -> bool {
        self.write.holders.len() - self.unconfirmed(acknowledged).len()
            >= self.write.min_commit_replicas
    }

    /// The named holders still unconfirmed once `acknowledged` members have
    /// answered, when fewer than the write's W are confirmed.
    pub(crate) fn unconfirmed_below_w(
        &self,
        acknowledged: &BTreeSet<NodeId>,
    ) -> Option<(usize, Vec<NodeId>)> {
        let unconfirmed = self.unconfirmed(acknowledged);
        (!self.reaches_w(acknowledged))
            .then(|| (self.write.holders.len() - unconfirmed.len(), unconfirmed))
    }
}

impl<T: DfsMessageTransport> NetworkedDfsService<T> {
    /// Whether every DFS metadata member of the cluster and every one of
    /// `participants` advertises the single-round write commit. Member
    /// records come from the retained configuration this operation already
    /// holds; nothing here reads KV.
    pub(crate) fn single_round_commit_supported(
        &mut self,
        participants: &BTreeSet<NodeId>,
    ) -> Result<bool, DfsError> {
        let Some(projection) = self.retained_replication_projection()? else {
            return Ok(false);
        };
        let revision = projection.revision();
        if self
            .writes
            .single_round_support
            .as_ref()
            .is_none_or(|(cached, _, _)| *cached != revision)
        {
            let Some(entries) =
                projection.entries(crate::write_configuration_projection::DFS_WRITE_CONFIGURATION_PREFIXES[3])
            else {
                return Ok(false);
            };
            let members = entries
                .iter()
                .map(|entry| entry.decode::<sinomo_core::ClusterMemberRecord>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(DfsError::from)?;
            let supporting = members
                .iter()
                .filter(|record| {
                    record.state.is_authorized()
                        && record.capabilities.iter().any(|capability| {
                            capability.as_str()
                                == sinomo_core::node::DFS_WRITE_SINGLE_ROUND_COMMIT_V1_CAPABILITY
                        })
                })
                .map(|record| record.node_id.clone())
                .collect::<BTreeSet<_>>();
            let every_metadata_member = crate::single_round::members_support_single_round(
                members.iter(),
                &BTreeSet::new(),
            );
            self.writes.single_round_support = Some((revision, every_metadata_member, supporting));
        }
        Ok(self
            .writes
            .single_round_support
            .as_ref()
            .is_some_and(|(_, every_metadata_member, supporting)| {
                *every_metadata_member && participants.is_subset(supporting)
            }))
    }

    /// Plan the holder side of one authority round for `payload`. `None` for a
    /// body that is not a current content write.
    ///
    /// A holder the change named after it confirmed is not asked again: the
    /// change is the evidence of its holding. That covers the primary that
    /// prepared the change, which stored the content first, so a successor
    /// needs nothing from the primary it replaced. A holder named before it
    /// answered confirms in every round that would commit the change: a
    /// required member by its acknowledgement, any other by its own answer.
    pub(crate) fn plan_holder_round(
        &mut self,
        required_members: &BTreeSet<NodeId>,
        payload: &DfsPreparedOperationPayload,
    ) -> Result<Option<DfsHolderRound>, DfsError> {
        let Some(write) = crate::single_round::prepared_write_holders(payload) else {
            return Ok(None);
        };
        let mut confirmed = write
            .holders
            .iter()
            .filter(|holder| !write.planned.contains(*holder))
            .cloned()
            .collect::<BTreeSet<_>>();
        // This node's own holding is checked locally whatever the change says.
        if write.holders.contains(&self.node_id)
            && self
                .local_object_version_manifest_size_if_matches(
                    &write.object_id,
                    &write.version,
                    &write.content_hash,
                )
                .is_none()
        {
            confirmed.remove(&self.node_id);
        }
        let pending = self
            .writes
            .pending_writes
            .get(&write.intent_id)
            .filter(|pending| {
                pending.object_id == write.object_id
                    && pending.version == write.version
                    && pending.content_hash == write.content_hash
            });
        // The write this process opened has reached no holder yet: its
        // content goes with the first message instead of after a question.
        let carry_content = pending.is_some_and(|pending| pending.named_holders.is_some());
        let content_size_bytes = pending
            .map(|pending| pending.size_bytes)
            .filter(|size| *size > 0)
            .or_else(|| {
                payload
                    .terminal_intent
                    .as_ref()
                    .and_then(|intent| intent.content_size_bytes)
            });
        if let Some(pending) = pending {
            confirmed.extend(
                pending
                    .confirmed_holders
                    .iter()
                    .filter(|holder| write.holders.contains(*holder))
                    .cloned(),
            );
        }
        let outside = write
            .holders
            .iter()
            .filter(|holder| !required_members.contains(*holder) && !confirmed.contains(*holder))
            .cloned()
            .collect::<BTreeSet<_>>();
        let stage_template = if outside.is_empty() {
            None
        } else {
            let prepared = payload.prepared_intent.as_ref();
            let object_metadata = prepared.and_then(|intent| intent.object_metadata.clone());
            let authority_shard = self.command_authority_shard_for_object(object_metadata.as_ref())?;
            Some(DfsStageBlobCommand {
                request_id: String::new(),
                intent_id: write.intent_id.clone(),
                file_system_id: write.file_system_id.clone(),
                object_id: write.object_id.clone(),
                expected_base_version: prepared.and_then(|intent| intent.base_version.clone()),
                version: write.version.clone(),
                content_hash: write.content_hash.clone(),
                bytes: Vec::new(),
                object_metadata,
                authority_shard,
                receipt_generation: 0,
                confirm_holding: true,
            })
        };
        if let Some(pending) = self.writes.pending_writes.get_mut(&write.intent_id) {
            // A fresh round asks afresh: an earlier answer of "missing" may
            // have been repaired by a later transfer.
            pending.missing_holders.clear();
        }
        let receipt_generations = payload
            .content_receipts
            .iter()
            .filter(|receipt| {
                receipt.receipt.object_id == write.object_id
                    && receipt.receipt.committed_version == write.version
            })
            .map(|receipt| (receipt.replica_node_id.clone(), receipt.generation))
            .collect();
        Ok(Some(DfsHolderRound {
            write,
            content: None,
            content_size_bytes,
            carry_content,
            outside,
            confirmed,
            stage_template,
            receipt_generations,
        }))
    }

    /// The write's bytes for a holder that needs them, when this node holds
    /// them and they fit one message.
    pub(crate) fn holder_round_content(&self, round: &mut DfsHolderRound) -> Option<bytes::Bytes> {
        if round.content.is_none() {
            let fits = |size: u64| size <= crate::protocol::DFS_SINGLE_ROUND_CONTENT_MAX_BYTES;
            let loaded = (round.content_size_bytes.is_none_or(fits))
                .then(|| self.content.open_blob_stream(&round.write.content_hash).ok())
                .flatten()
                .filter(|reader| fits(reader.size_bytes()))
                .and_then(|_| self.content.read_blob(&round.write.content_hash).ok())
                .filter(|bytes| crate::content_hash(bytes) == round.write.content_hash)
                .map(bytes::Bytes::from);
            round.content = Some(loaded);
        }
        round.content.clone().flatten()
    }

    /// The content a prepared change carries to a member it names a holder.
    pub(crate) fn holder_round_carried_content(
        &self,
        round: &mut DfsHolderRound,
    ) -> Option<DfsPreparedHolderContent> {
        let bytes = self.holder_round_content(round)?;
        Some(DfsPreparedHolderContent {
            object_id: round.write.object_id.clone(),
            version: round.write.version.clone(),
            content_hash: round.write.content_hash.clone(),
            bytes,
        })
    }

    /// Mark this write's pending transfer as collecting holder answers for an
    /// authority round, or release it. While collecting, a stage reply
    /// records only its holder's answer.
    pub(crate) fn set_collecting_holder_confirmations(
        &mut self,
        round: &DfsHolderRound,
        collecting: bool,
    ) {
        if let Some(pending) = self.writes.pending_writes.get_mut(&round.write.intent_id) {
            pending.collecting_holder_confirmations = collecting;
        }
    }

    /// Build the message that asks one holder outside the required members to
    /// confirm its holding, with the content when `with_content`. `None`
    /// when this node keeps no transfer state for the write or has no content
    /// to send.
    fn holder_confirmation_request(
        &mut self,
        round: &mut DfsHolderRound,
        target_node_id: &NodeId,
        with_content: bool,
    ) -> Result<Option<DfsRoutedMessage>, DfsError> {
        let Some(mut command) = round.stage_template.clone() else {
            return Ok(None);
        };
        if with_content {
            let Some(bytes) = self.holder_round_content(round) else {
                return Ok(None);
            };
            command.bytes = bytes.to_vec();
            command.confirm_holding = false;
        }
        // The answer is correlated with this node's transfer state for the
        // write, which a successor rebuilds from the write's durable row.
        self.restore_pending_write_for_intent_if_missing(
            &round.write.intent_id,
            &round.write.object_id,
        )?;
        command.receipt_generation = round
            .receipt_generations
            .get(target_node_id)
            .copied()
            .unwrap_or(0);
        let request_id = match self
            .writes
            .pending_writes
            .get(&round.write.intent_id)
            .map(|pending| pending.stage_inflight_request_ids.get(target_node_id).cloned())
        {
            Some(Some(request_id)) => request_id,
            Some(None) => self.next_request_id(),
            None => return Ok(None),
        };
        command.request_id = request_id.clone();
        let pending = self
            .writes
            .pending_writes
            .get_mut(&round.write.intent_id)
            .expect("pending write checked above");
        pending
            .stage_inflight_request_ids
            .insert(target_node_id.clone(), request_id);
        pending.missing_holders.remove(target_node_id);
        pending.collecting_holder_confirmations = true;
        Ok(Some(self.next_dfs_routed_message(
            target_node_id,
            DfsNetworkMessage::StageBlob(command),
        )))
    }

    /// Ask one holder outside the required members to confirm its holding.
    /// `Some(true)` when the call runs on `fanout` and its answer arrives as a
    /// fan-out event, `Some(false)` when it ran over the ordinary routed path
    /// and its answer is already inbound, `None` when nothing was sent.
    pub(crate) fn send_holder_confirmation_request(
        &mut self,
        fanout: Option<&mut DfsMetadataAuthorityFanout>,
        round: &mut DfsHolderRound,
        target_node_id: &NodeId,
        with_content: bool,
    ) -> Result<Option<bool>, DfsError> {
        let Some(mut message) = self.holder_confirmation_request(round, target_node_id, with_content)?
        else {
            return Ok(None);
        };
        if let Some(fanout) = fanout {
            match self
                .transport
                .send_routed_message_on_metadata_authority_fanout(fanout, message)
            {
                Ok(None) => return Ok(Some(true)),
                Ok(Some(returned)) => message = returned,
                Err(_) => return Ok(None),
            }
        }
        match self.send_routed_dfs_message_if_routable(message) {
            Ok(true) => Ok(Some(false)),
            Ok(false) | Err(DfsError::Network { .. } | DfsError::NetworkDelivery { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Collect the confirmations of the named holders outside the required
    /// members when no member is asked in the same round.
    pub(crate) fn collect_outside_holder_confirmations(
        &mut self,
        round: &mut DfsHolderRound,
    ) -> Result<(), DfsError> {
        let mut with_content = round.carry_content;
        loop {
            let mut asked = Vec::new();
            for target_node_id in round.outside.clone() {
                if self
                    .send_holder_confirmation_request(None, round, &target_node_id, with_content)?
                    .is_some()
                {
                    asked.push(target_node_id);
                }
            }
            if asked.is_empty() {
                return Ok(());
            }
            self.process_incoming()?;
            let mut missing = false;
            for target_node_id in asked {
                match self.holder_confirmation_answer(round, &target_node_id) {
                    Some(true) => {
                        round.outside.remove(&target_node_id);
                        round.confirmed.insert(target_node_id);
                    }
                    Some(false) => missing = true,
                    None => {}
                }
            }
            // A holder that lacks the content is sent it once.
            if !missing || with_content {
                return Ok(());
            }
            with_content = true;
        }
    }

    /// What one outside holder has answered so far: `Some(true)` confirmed,
    /// `Some(false)` content missing, `None` no answer yet.
    pub(crate) fn holder_confirmation_answer(
        &self,
        round: &DfsHolderRound,
        target_node_id: &NodeId,
    ) -> Option<bool> {
        let pending = self.writes.pending_writes.get(&round.write.intent_id)?;
        if pending.confirmed_holders.contains(target_node_id) {
            Some(true)
        } else if pending.missing_holders.contains(target_node_id) {
            Some(false)
        } else {
            None
        }
    }

    /// Record a holder's own answer about its content during a commit round.
    /// The round that asked commits; the reply itself changes no intent.
    pub(crate) fn record_holder_confirmation_answer(
        &mut self,
        response: DfsStageBlobResponse,
    ) -> Result<Option<NetworkedDfsServiceEvent>, DfsError> {
        let rejected = |response: DfsStageBlobResponse, reason: String| {
            Ok(Some(NetworkedDfsServiceEvent::BlobStageRejected {
                intent_id: response.intent_id,
                object_id: response.object_id,
                replica_node_id: response.replica_node_id,
                reason,
            }))
        };
        let Some(pending_hash) = self
            .writes
            .pending_writes
            .get(&response.intent_id)
            .map(|pending| pending.content_hash.clone())
        else {
            let reason = format!("missing pending write for stage response: {}", response.intent_id);
            return rejected(response, reason);
        };
        if let Err(error) = self.ensure_stage_response_matches_pending(&response, &pending_hash) {
            return rejected(response, error.to_string());
        }
        let pending = self
            .writes
            .pending_writes
            .get_mut(&response.intent_id)
            .expect("pending write checked above");
        pending
            .stage_inflight_request_ids
            .remove(&response.replica_node_id);
        pending.stage_retries.remove(&response.replica_node_id);
        match &response.result {
            DfsBlobTransferResult::Durable { content_hash }
            | DfsBlobTransferResult::Committed { content_hash }
                if *content_hash == pending_hash =>
            {
                pending.missing_holders.remove(&response.replica_node_id);
                pending
                    .confirmed_holders
                    .insert(response.replica_node_id.clone());
                Ok(Some(NetworkedDfsServiceEvent::BlobStaged {
                    intent_id: response.intent_id,
                    object_id: response.object_id,
                    version: response.version,
                    replica_node_id: response.replica_node_id,
                    content_hash: pending_hash,
                }))
            }
            DfsBlobTransferResult::Rejected { reason } => {
                pending
                    .missing_holders
                    .insert(response.replica_node_id.clone());
                let reason = reason.clone();
                rejected(response, reason)
            }
            _ => {
                pending
                    .missing_holders
                    .insert(response.replica_node_id.clone());
                rejected(response, "holder confirmed other content".into())
            }
        }
    }

    /// The holders a new write's single-round prepared change names: the
    /// copies already durable, every desired replica that is a required
    /// member of the commit, and further desired replicas only as far as W
    /// still needs them. The commit waits for a required member's
    /// acknowledgement anyway, so naming it makes the write wait for nothing
    /// more; and a member the shard record removes before it confirms does
    /// not hold the write back, because W of the named holders is enough.
    /// `None` when the write cannot use the exchange: its content does not
    /// fit one message, this node does not hold it, a participant does not
    /// advertise the exchange, or too few holders can be named.
    pub(crate) fn single_round_named_holders(
        &mut self,
        intent: &DistributedWriteIntent,
        shard: &DfsMetadataShardConfig,
        durable: &[NodeId],
        content_hash: &str,
        content_size_bytes: u64,
    ) -> Result<Option<BTreeSet<NodeId>>, DfsError> {
        if content_size_bytes > crate::protocol::DFS_SINGLE_ROUND_CONTENT_MAX_BYTES {
            return Ok(None);
        }
        // The primary stores the content before it prepares the change that
        // names its holders. Content only its requester holds is fetched and
        // staged first.
        if self
            .local_object_version_manifest_size_if_matches(
                &intent.object_id,
                &intent.target_version,
                content_hash,
            )
            .is_none()
        {
            return Ok(None);
        }
        let Some(context) = self.retained_metadata_replica_context(
            &shard.file_system_id,
            &DfsMetadataShardId::new(shard.shard_id.clone()),
        )?
        else {
            return Ok(None);
        };
        if context.shard != *shard {
            return Ok(None);
        }
        let w = intent.policy.min_commit_replicas;
        let required_members = self
            .metadata_participant_requirement(&context, w)?
            .required_node_ids(shard);
        let mut named = durable
            .iter()
            .filter(|node| intent.desired_replica_nodes.contains(*node))
            .cloned()
            .collect::<BTreeSet<_>>();
        named.extend(
            intent
                .desired_replica_nodes
                .iter()
                .filter(|node| **node != self.node_id && required_members.contains(*node))
                .cloned(),
        );
        for node in &intent.desired_replica_nodes {
            if named.len() >= w {
                break;
            }
            if *node != self.node_id {
                named.insert(node.clone());
            }
        }
        if named.len() < w {
            return Ok(None);
        }
        let mut participants = named.clone();
        participants.extend(required_members);
        participants.insert(shard.primary_node_id.clone());
        participants.extend(shard.replica_node_ids.iter().cloned());
        if !self.single_round_commit_supported(&participants)? {
            return Ok(None);
        }
        Ok(Some(named))
    }

    /// Withdraw the receipts a committed change sealed for holders that never
    /// confirmed: a required member the shard record removed while the
    /// change was prepared, or a holder whose answer the commit no longer
    /// needed. The commit counted W confirmed holders without them; their
    /// slots go back to repair exactly as a location found missing does.
    pub(crate) fn withdraw_unconfirmed_holder_receipts(
        &mut self,
        write: &DfsPreparedWriteHolders,
        unconfirmed: &[NodeId],
    ) {
        for holder in unconfirmed {
            if let Err(error) = self.mark_remote_read_location_missing(
                &write.object_id,
                &write.version,
                &Some(write.content_hash.clone()),
                holder,
            ) {
                // The slot stays recorded until a read or a repair finds it
                // missing, as for content a holder lost.
                tracing::warn!(
                    target: "sinomo.dfs.metadata",
                    object_id = %write.object_id,
                    version = %write.version,
                    holder = %holder,
                    %error,
                    "receipt of an unconfirmed holder was not withdrawn"
                );
            }
        }
    }

    /// Whether the prepared write `operation_id` may still be aborted by this
    /// node alone: this process appended it and has sent it to no
    /// participant. After that the change is resolved by commit or by a
    /// superseding prepared change.
    pub(crate) fn prepared_write_is_unsent(&self, operation_id: &str) -> bool {
        self.writes.unsent_prepared_writes.contains(operation_id)
    }

    /// The prepared write `operation_id` is about to reach a participant.
    pub(crate) fn mark_prepared_write_sent(&mut self, operation_id: &str) {
        self.writes.unsent_prepared_writes.remove(operation_id);
    }
}
