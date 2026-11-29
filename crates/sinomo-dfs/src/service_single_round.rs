//! The primary's side of the single-round replicated write commit.
//!
//! Whoever commits a prepared content write first re-establishes its commit
//! point: every required member's acknowledgement and W confirmed named
//! holders. A holder is confirmed by a receipt the prepare recorded, by its
//! own answer, or, for a required member the change names, by its
//! acknowledgement. The committing node of a change that names holders
//! before they answer confirms itself only from its own content store. The
//! commit does not wait for the remaining named holders: its record lists
//! them, and they get no receipt.

use sinomo_core::node::NodeId;
use std::collections::BTreeSet;

use crate::single_round::DfsPreparedWriteHolders;
use crate::*;

/// What committing one prepared content write needs from its named holders
/// during one authority round.
#[derive(Debug)]
pub(crate) struct DfsHolderRound {
    pub(crate) write: DfsPreparedWriteHolders,
    local_node_id: NodeId,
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
    /// Named holders known to hold the content whatever the members answer:
    /// those whose receipt the prepare recorded, this node when its own
    /// content store holds the content, and holders whose own answer
    /// confirmed it.
    confirmed: BTreeSet<NodeId>,
    /// Participants that advertise the exchange. Only they are sent its
    /// fields, and only their acknowledgement is a content confirmation.
    supporting: BTreeSet<NodeId>,
    /// The stage command each outside holder is sent, without content.
    stage_template: Option<DfsStageBlobCommand>,
    /// The receipt-slot generation the change seals for each named holder.
    receipt_generations: std::collections::BTreeMap<NodeId, u64>,
}

impl DfsHolderRound {
    /// Whether `node_id` is a required member this round sends the content
    /// with the frames: the change names it a holder and it advertises the
    /// exchange.
    pub(crate) fn carries_content_to(&self, node_id: &NodeId) -> bool {
        self.write.holders.contains(node_id) && self.supporting.contains(node_id)
    }

    /// Whether `holder` is confirmed once `acknowledged` members have
    /// answered. A named member's acknowledgement is its confirmation, since
    /// it acknowledges only while it holds the content. This node is in
    /// every acknowledged set, which confirms nothing about its content.
    fn is_confirmed(&self, holder: &NodeId, acknowledged: &BTreeSet<NodeId>) -> bool {
        self.confirmed.contains(holder)
            || (*holder != self.local_node_id
                && acknowledged.contains(holder)
                && self.supporting.contains(holder))
    }

    /// An outside holder's own answer confirmed its content.
    pub(crate) fn confirm_outside(&mut self, holder: &NodeId) {
        self.outside.remove(holder);
        self.confirmed.insert(holder.clone());
    }

    /// The named holders that have not confirmed once `acknowledged`
    /// members have answered.
    pub(crate) fn unconfirmed(&self, acknowledged: &BTreeSet<NodeId>) -> Vec<NodeId> {
        self.write
            .holders
            .iter()
            .filter(|holder| !self.is_confirmed(holder, acknowledged))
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

    /// The holders a commit made now leaves without a receipt: those the
    /// change named before they answered that are still unconfirmed. A
    /// receipt the prepare recorded stays a recorded fact.
    pub(crate) fn unrecorded(&self, acknowledged: &BTreeSet<NodeId>) -> Vec<NodeId> {
        self.unconfirmed(acknowledged)
            .into_iter()
            .filter(|holder| self.write.planned.contains(holder))
            .collect()
    }
}

impl<T: DfsMessageTransport> NetworkedDfsService<T> {
    /// Who advertises the single-round write commit: whether every DFS
    /// metadata member of the cluster does, and the members that do. Member
    /// records come from the retained configuration this operation already
    /// holds; nothing here reads KV. `None` without that configuration.
    fn single_round_support(&mut self) -> Result<Option<(bool, &BTreeSet<NodeId>)>, DfsError> {
        let Some(projection) = self.retained_replication_projection()? else {
            return Ok(None);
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
                return Ok(None);
            };
            let members = entries
                .iter()
                .map(|entry| entry.decode::<sinomo_core::ClusterMemberRecord>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(DfsError::from)?;
            let supporting = members
                .iter()
                .filter(|record| crate::single_round::member_supports_single_round(record))
                .map(|record| record.node_id.clone())
                .collect::<BTreeSet<_>>();
            let every_metadata_member =
                crate::single_round::members_support_single_round(members.iter());
            self.writes.single_round_support = Some((revision, every_metadata_member, supporting));
        }
        Ok(self
            .writes
            .single_round_support
            .as_ref()
            .map(|(_, every_metadata_member, supporting)| (*every_metadata_member, supporting)))
    }

    /// Whether this node's routing has a path to `node_id`, as far as the
    /// network layer says: only its verdict that the peer has no path counts
    /// against one. A service outside a runtime host has no verdicts.
    fn network_has_path_to(&self, node_id: &NodeId) -> bool {
        *node_id == self.node_id
            || self
                .node_data_dir
                .as_ref()
                .and_then(|data_dir| {
                    crate::runtime_host::registered_dfs_runtime_host(data_dir)
                        .ok()
                        .flatten()
                })
                .is_none_or(|host| {
                    host.object_rpc.availability(node_id)
                        != sinomo_core::network::RoutedAvailability::NoPath
                })
    }

    /// Plan the holder side of one authority round for `payload`. `None` for a
    /// body that is not a current content write.
    ///
    /// A holder whose receipt the prepare recorded is not asked again: the
    /// change is the evidence of its holding. That covers the primary that
    /// prepared the change, which stored the content first, so a successor
    /// needs nothing from the primary it replaced. A holder named before it
    /// answered confirms in every round that would commit the change: a
    /// required member by its acknowledgement, any other by its own answer,
    /// and this node, in any change that names a holder that way, only while
    /// its own content store holds the content.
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
        // In a change that names holders before they answer, this node
        // answers for itself from its own content store alone, whatever the
        // change or an earlier round says about it. A change of the staged
        // transfer names every holder after it confirmed and commits on
        // those recorded receipts; a copy this node lost since is found by
        // the commit's own content check and becomes repair work.
        if !write.planned.is_empty() {
            confirmed.remove(&self.node_id);
            if write.holders.contains(&self.node_id)
                && self
                    .local_object_version_manifest_size_if_matches(
                        &write.object_id,
                        &write.version,
                        &write.content_hash,
                    )
                    .is_some()
            {
                confirmed.insert(self.node_id.clone());
            }
        }
        let supporting = self
            .single_round_support()?
            .map(|(_, supporting)| {
                write
                    .holders
                    .iter()
                    .filter(|holder| supporting.contains(*holder))
                    .cloned()
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        let outside = write
            .holders
            .iter()
            .filter(|holder| {
                **holder != self.node_id
                    && !required_members.contains(*holder)
                    && !confirmed.contains(*holder)
            })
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
                expected_base_version: write.base_version.clone(),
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
            local_node_id: self.node_id.clone(),
            content: None,
            content_size_bytes,
            carry_content,
            outside,
            confirmed,
            supporting,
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
        // A holder that does not advertise the exchange is never sent the
        // question: it is sent the content as an ordinary staged transfer,
        // when this node holds it, and its durable answer confirms it.
        if with_content || !round.supporting.contains(target_node_id) {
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

    /// The holders a new write's single-round prepared change names: every
    /// desired replica. A required member among them gets the content with
    /// its frames and any other gets it in parallel; the commit needs W of
    /// them and waits for no more, and a holder that has not confirmed by
    /// then is left to repair. `None` when the write cannot use the exchange:
    /// its content does not fit one message, this node does not hold it, a
    /// participant does not advertise the exchange, or the network reports
    /// no path to all but fewer than W of the holders. The staged transfer
    /// then runs, which keeps such a write open instead of prepared.
    pub(crate) fn single_round_named_holders(
        &mut self,
        intent: &DistributedWriteIntent,
        shard: &DfsMetadataShardConfig,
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
        let named = intent
            .desired_replica_nodes
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        // The network is asked about no more holders than it takes to find W.
        if named.len() < w
            || named
                .iter()
                .filter(|holder| self.network_has_path_to(holder))
                .take(w)
                .count()
                < w
        {
            return Ok(None);
        }
        let mut participants = named.clone();
        participants.extend(
            self.metadata_participant_requirement(&context, w)?
                .required_node_ids(shard),
        );
        participants.insert(shard.primary_node_id.clone());
        participants.extend(shard.replica_node_ids.iter().cloned());
        let supported = self
            .single_round_support()?
            .is_some_and(|(every_metadata_member, supporting)| {
                every_metadata_member && participants.is_subset(supporting)
            });
        Ok(supported.then_some(named))
    }

    /// The run of this node that this service belongs to.
    fn node_run(&self) -> crate::single_round::DfsNodeRun {
        self.node_data_dir
            .as_ref()
            .and_then(|data_dir| {
                crate::runtime_host::registered_dfs_runtime_host(data_dir)
                    .ok()
                    .flatten()
            })
            .map(|host| std::sync::Arc::downgrade(&host))
    }

    /// This call appended the prepared write `operation_id` and has sent it
    /// to no participant: until a round of it starts, this node alone may
    /// still abort it.
    pub(crate) fn note_prepared_write_unsent(&self, operation_id: &str) {
        crate::single_round::note_prepared_write_unsent(
            &self.node_id,
            self.node_run(),
            operation_id,
        );
    }

    /// Whether the prepared write `operation_id` may still be aborted by this
    /// node alone: this run of the node appended it and no authority round of
    /// it has started here. After that the change is resolved by commit or by
    /// a superseding prepared change.
    pub(crate) fn prepared_write_is_unsent(&self, operation_id: &str) -> bool {
        crate::single_round::prepared_write_is_unsent(
            &self.node_id,
            &self.node_run(),
            operation_id,
        )
    }
}
