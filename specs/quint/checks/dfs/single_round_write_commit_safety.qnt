/// Safety and witnesses for the single-round replicated write commit.
/// A bounded result for one W=2 write that names two or three holders on a
/// two-member write set; it is not a proof of holder substitution, repair,
/// larger write sets or Rust conformance.
module dfs_single_round_write_commit_safety {
  import dfs_single_round_write_commit.* from "../../models/dfs/single_round_write_commit"

  def committed = s.committedByPrimary or s.committedBySuccessor
  /// A commit is recorded while the primary has it applied or durable, or once
  /// the successor made it.
  def commitRecorded = s.applied or s.primaryCommitRecord or s.committedBySuccessor
  /// A prepared change exists only after its primary stored the content, which
  /// is why no later primary asks the original one to confirm its holding.
  def preparedChangeImpliesPrimaryContent =
    (s.primaryPrepare or s.memberFrames) implies s.primaryContent
  def commitPointHasWHoldersAndEveryMember = s.mode == Sound and committed implies all {
    holdersWithContent(s).size() >= W, s.memberFrames,
  }
  def memberAcknowledgementConfirmsItsContent =
    s.mode == Sound and s.memberAcknowledged implies all {
      s.memberFrames, s.holders.contains(Member) implies s.memberContent,
    }
  /// Whoever serves after success can re-establish the commit point from what
  /// is durable: the change on every member and the content on W named holders.
  def acknowledgedChangeStaysCommittable = s.mode == Sound and s.success implies all {
    not(s.aborted), s.memberFrames, holdersWithContent(s).size() >= W,
    s.committedByPrimary implies s.primaryPrepare,
  }
  /// Every recorded receipt belongs to a named holder that durably holds the
  /// content, whether the prepared change or a commit recorded it.
  def recordedReceiptsAreFacts =
    s.mode == Sound implies s.receipts.subseteq(holdersWithContent(s))
  /// The prepared change records the primary's receipt and no commit drops it.
  def preparedChangeRecordsPrimaryReceipt =
    s.mode == Sound and s.primaryPrepare implies s.receipts.contains(Primary)
  /// A commit leaves unconfirmed holders without a receipt only beyond W.
  def recordedCommitKeepsWReceipts =
    s.mode == Sound and commitRecorded implies s.receipts.size() >= W
  def abortOnlyBeforeAnyParticipantWasSent =
    s.mode == Sound and s.aborted implies not(sentToAnyParticipant(s))
  def abortedChangeNeverCommits = s.mode == Sound and s.aborted implies not(committed)
  def successorCommitsOnlyWhatItHolds = s.committedBySuccessor implies s.memberFrames
  def safety = all {
    preparedChangeImpliesPrimaryContent, commitPointHasWHoldersAndEveryMember,
    memberAcknowledgementConfirmsItsContent, acknowledgedChangeStaysCommittable,
    recordedReceiptsAreFacts, preparedChangeRecordsPrimaryReceipt,
    recordedCommitKeepsWReceipts, abortOnlyBeforeAnyParticipantWasSent,
    abortedChangeNeverCommits, successorCommitsOnlyWhatItHolds,
  }

  def sound = s.mode == Sound
  def witnessMemberHolderCommitsInOneExchange = all {
    sound, s.last == CommittedByPrimary, s.holders == Set(Primary, Member), s.crashes == 0,
  }
  def witnessOutsideHolderCommitsInOneExchange = all {
    sound, s.last == CommittedByPrimary, s.holders == Set(Primary, Outside), s.crashes == 0,
  }
  def witnessSuccessBeforeDurableCommitRecord =
    sound and s.success and not(s.primaryCommitRecord) and s.last == PrimaryCrashed
  def witnessRestartedPrimaryCommitsAcknowledgedChangeAgain =
    sound and s.last == CommittedByPrimary and s.recommitted
  def witnessSuccessorCommitsAcknowledgedChange =
    sound and s.last == CommittedBySuccessor and s.committedByPrimary
  def witnessSuccessorCommitsChangeTheCallerNeverSawSucceed =
    sound and s.last == CommittedBySuccessor and not(s.committedByPrimary)
  def witnessSuccessorConfirmsOutsideHolderBeforeCommit =
    sound and s.last == CommittedBySuccessor and s.holders == Set(Primary, Outside)
  def witnessUnconfirmedOutsideHolderLeavesChangePrepared = all {
    sound, s.serving == Member, s.memberFrames, s.holders == Set(Primary, Outside),
    not(s.outsideContent), not(s.committedBySuccessor), s.last == MemberTookOver,
  }
  def witnessLostMemberMessageLeavesNothingToRecover =
    sound and s.serving == Member and not(s.memberFrames) and s.primaryPrepare
  def witnessAbortBeforeSend = sound and s.aborted
  // More named holders than W: the commit does not wait for the third.
  def witnessCommitDropsUnconfirmedThirdHolder = all {
    sound, s.last == CommittedByPrimary, s.receipts == Set(Primary, Member),
    unconfirmedHolders(s) == Set(Outside),
  }
  def witnessCommitRecordsThirdHolderThatConfirmed = all {
    sound, s.last == CommittedByPrimary, s.receipts == Set(Primary, Member, Outside),
  }
  def witnessDroppedHolderStoresContentLaterWithoutReceipt = all {
    sound, commitRecorded, s.last == OutsideStored, not(s.receipts.contains(Outside)),
  }
  // Frames without content at a member that the change names.
  def witnessMemberWithFramesButNoContentRefuses = sound and s.last == MemberRefused
  def witnessRefusingMemberAcknowledgesOnceContentArrives =
    sound and s.last == MemberAcknowledged and s.memberRefused
  def witnessSuccessorWithoutContentLeavesChangePrepared = all {
    sound, s.last == MemberTookOver, s.memberFrames, s.holders == Set(Primary, Member),
    not(s.memberContent), not(s.committedBySuccessor),
  }
  /// The exchange never carried the content to the member, so it holds the
  /// bytes from the caller's retry.
  def witnessSuccessorCommitsAfterContentReachesIt = all {
    sound, s.last == CommittedBySuccessor, s.holders == Set(Primary, Member),
    not(s.memberMessage), s.receipts == Set(Primary, Member),
  }
  def witnessSuccessorWithoutContentCommitsOnOtherHolders = all {
    sound, s.last == CommittedBySuccessor, not(s.memberContent),
    s.receipts == Set(Primary, Outside), unconfirmedHolders(s) == Set(Member),
  }
  def witnessSuccessorThatDroppedItselfStoresContentLaterWithoutReceipt = all {
    sound, s.committedBySuccessor, s.last == SuccessorStoredContent,
    not(s.receipts.contains(Member)),
  }
  // Negative controls: each broken mode reaches the state its rule excludes.
  def witnessBrokenCommitWithoutHolderLacksACopy =
    s.mode == CommitWithoutHolder and committed and holdersWithContent(s).size() < W
  def witnessBrokenAcknowledgementWithoutContentLacksACopy = all {
    s.mode == AcknowledgeWithoutContent, s.committedByPrimary,
    s.holders == Set(Primary, Member), not(s.memberContent),
  }
  def witnessBrokenAbortAfterSendIsCommittedBySuccessor =
    s.mode == AbortAfterSend and s.aborted and s.committedBySuccessor
  def witnessBrokenRecordUnconfirmedReceiptNamesHolderWithoutContent = all {
    s.mode == RecordUnconfirmedReceipt, commitRecorded,
    not(s.receipts.subseteq(holdersWithContent(s))),
  }
  def witnessBrokenSelfConfirmWithoutContentLacksACopy = all {
    s.mode == SelfConfirmWithoutContent, s.committedBySuccessor,
    holdersWithContent(s).size() < W,
  }
}
