/// Safety and witnesses for the single-round replicated write commit.
/// A bounded result for one write whose content W is 1 or 2 and that names two
/// or three holders on a two-member write set; it is not a proof of holder
/// substitution, the repair transfer, larger W, larger write sets or Rust
/// conformance.
module dfs_single_round_write_commit_safety {
  import dfs_single_round_write_commit.* from "../../models/dfs/single_round_write_commit"

  def committed = s.committedByPrimary or s.committedBySuccessor
  /// The serving node's journal holds a commit of the change.
  def commitRecorded = commitRecordedAtServing(s)
  /// A prepared change exists only after its primary stored the content, which
  /// is why no later primary asks the original one to confirm its holding.
  def preparedChangeImpliesPrimaryContent =
    (s.primaryPrepare or s.memberFrames) implies s.primaryContent
  def commitPointHasWHoldersAndEveryMember = s.mode == Sound and committed implies all {
    holdersWithContent(s).count() >= s.w, s.memberFrames,
  }
  /// The member acknowledges only a change it durably holds, and says that it
  /// holds the content only while it is a named holder that does.
  def memberStatementMatchesItsContent = s.mode == Sound implies all {
    s.memberAcknowledged implies s.memberFrames,
    s.memberStated implies (s.memberAcknowledged and s.holders.member and s.memberContent),
  }
  /// Whoever serves after success can re-establish the commit point from what
  /// is durable: the change on every member and the content on W named holders.
  def acknowledgedChangeStaysCommittable = s.mode == Sound and s.success implies all {
    not(s.aborted), s.memberFrames, holdersWithContent(s).count() >= s.w,
    s.committedByPrimary implies s.primaryPrepare,
  }
  /// Every recorded receipt belongs to a named holder that durably holds the
  /// content: the ones in the serving node's tables, the ones a commit
  /// recorded, and the late ones in the primary's journal and on the member.
  def recordedReceiptsAreFacts = s.mode == Sound implies
    s.receipts.join(s.commitReceipts).join(s.lateDurable).join(s.memberLate)
      .within(holdersWithContent(s))
  /// The prepared change records the primary's receipt and nothing drops it.
  def preparedChangeRecordsPrimaryReceipt =
    s.mode == Sound and servingHoldsPrepare(s) implies s.receipts.primary
  /// A commit leaves unconfirmed holders without a receipt only beyond W, and
  /// no later step removes a receipt it recorded: losing a late receipt takes
  /// nothing else.
  def recordedCommitKeepsItsWReceipts = s.mode == Sound and commitRecorded implies all {
    s.commitReceipts.count() >= s.w, s.commitReceipts.within(s.receipts),
  }
  /// A receipt beyond the prepared change's exists only behind a recorded
  /// commit, and a late one only behind a durable commit record.
  def lateReceiptsFollowARecordedCommit = s.mode == Sound implies all {
    not(commitRecorded) implies s.receipts.within(primaryOnly),
    s.lateDurable != nobody implies s.primaryCommitRecord,
  }
  /// The member holds no more of the primary's journal than is durable there.
  def replicationCarriesOnlyTheDurableJournal = all {
    s.memberCommitRecord implies (s.primaryCommitRecord and s.memberFrames),
    s.memberLate.within(s.lateDurable),
  }
  def abortOnlyBeforeAnyParticipantWasSent =
    s.mode == Sound and s.aborted implies not(sentToAnyParticipant(s))
  def abortedChangeNeverCommits = s.mode == Sound and s.aborted implies not(committed)
  def successorCommitsOnlyWhatItHolds = s.committedBySuccessor implies s.memberFrames
  def safety = all {
    preparedChangeImpliesPrimaryContent, commitPointHasWHoldersAndEveryMember,
    memberStatementMatchesItsContent, acknowledgedChangeStaysCommittable,
    recordedReceiptsAreFacts, preparedChangeRecordsPrimaryReceipt,
    recordedCommitKeepsItsWReceipts, lateReceiptsFollowARecordedCommit,
    replicationCarriesOnlyTheDurableJournal, abortOnlyBeforeAnyParticipantWasSent,
    abortedChangeNeverCommits, successorCommitsOnlyWhatItHolds,
  }

  def sound = s.mode == Sound
  def witnessMemberHolderCommitsInOneExchange = all {
    sound, s.w == 2, s.last == CommittedByPrimary, s.holders == primaryAndMember,
    s.crashes == 0,
  }
  def witnessOutsideHolderCommitsInOneExchange = all {
    sound, s.w == 2, s.last == CommittedByPrimary, s.holders == primaryAndOutside,
    s.crashes == 0,
  }
  def witnessSuccessBeforeDurableCommitRecord =
    sound and s.success and not(s.primaryCommitRecord) and s.last == PrimaryCrashed
  def witnessRestartedPrimaryCommitsAcknowledgedChangeAgain =
    sound and s.last == CommittedByPrimary and s.recommitted
  def witnessSuccessorCommitsAcknowledgedChange =
    sound and s.last == CommittedBySuccessor and s.committedByPrimary
  def witnessSuccessorCommitsChangeTheCallerNeverSawSucceed =
    sound and s.last == CommittedBySuccessor and not(s.committedByPrimary)
  def witnessSuccessorConfirmsOutsideHolderBeforeCommit = all {
    sound, s.w == 2, s.last == CommittedBySuccessor, s.holders == primaryAndOutside,
  }
  def witnessUnconfirmedOutsideHolderLeavesChangePrepared = all {
    sound, s.w == 2, s.serving == Member, s.memberFrames, s.holders == primaryAndOutside,
    not(s.outsideContent), not(commitRecorded), s.last == MemberTookOver,
  }
  def witnessLostMemberMessageLeavesNothingToRecover =
    sound and s.serving == Member and not(s.memberFrames) and s.primaryPrepare
  def witnessAbortBeforeSend = sound and s.aborted
  // More named holders than W: the commit does not wait for the others.
  def witnessCommitDropsUnconfirmedThirdHolder = all {
    sound, s.w == 2, s.last == CommittedByPrimary, s.receipts == primaryAndMember,
    unconfirmedHolders(s) == outsideOnly,
  }
  def witnessCommitRecordsThirdHolderThatConfirmed = all {
    sound, s.last == CommittedByPrimary, s.receipts == everyNode,
  }
  def witnessDroppedHolderStoresContentLaterWithoutReceipt = all {
    sound, commitRecorded, s.last == OutsideStored, not(s.receipts.outside),
  }
  // W=1: the commit needs no content but the primary's.
  def witnessWOneMemberHolderConfirmsInTheExchange = all {
    sound, s.w == 1, s.last == CommittedByPrimary, s.receipts == primaryAndMember,
    s.crashes == 0,
  }
  def witnessWOneCommitsOnThePrimaryCopyAlone = all {
    sound, s.w == 1, s.last == CommittedByPrimary, holdersWithContent(s) == primaryOnly,
    s.receipts == primaryOnly,
  }
  // Frames without content at a member that the change names.
  def witnessMemberWithContentBeforeFrames = all {
    sound, s.last == MemberStoredContent, s.memberContent, not(s.memberFrames),
    not(s.memberAcknowledged), not(s.success),
  }
  def witnessMemberWithFramesButNoContentAcknowledgesWithoutIt =
    sound and s.last == MemberAcknowledgedWithoutContent
  def witnessMemberStatesItsContentOnceItArrives =
    sound and s.last == MemberAcknowledged and s.memberLacked and s.memberStated
  def witnessCommitLeavesOutMemberThatLacksContent = all {
    sound, s.w == 2, s.last == CommittedByPrimary, s.memberAcknowledged, not(s.memberStated),
    s.receipts == primaryAndOutside, unconfirmedHolders(s) == memberOnly,
  }
  // A receipt recorded after the commit.
  def witnessWOneRecordsOutsideHolderLater = all {
    sound, s.w == 1, s.last == LateReceiptRecorded, s.commitReceipts == primaryOnly,
    s.receipts.outside,
  }
  def witnessWOneRecordsMemberThatAcknowledgedWithoutContentLater = all {
    sound, s.w == 1, s.last == LateReceiptRecorded, s.memberLacked,
    not(s.commitReceipts.member), s.receipts.member,
  }
  def witnessLateReceiptIsLostWithItsPrimaryBeforeItIsDurable = all {
    sound, s.last == PrimaryCrashed, s.lateLost, s.primaryCommitRecord,
    s.receipts == s.commitReceipts.join(s.lateDurable),
  }
  def witnessSuccessorLacksLateReceiptThePrimaryRecorded = all {
    sound, s.last == MemberTookOver, s.lateDurable != nobody,
    s.lateDurable.meet(s.receipts) == nobody,
  }
  def witnessSuccessorHoldsReplicatedLateReceipt = all {
    sound, s.last == MemberTookOver, s.memberLate != nobody,
    s.memberLate.within(s.receipts),
  }
  def witnessSuccessorRecordsLateReceiptItself =
    sound and s.last == LateReceiptRecordedBySuccessor
  def witnessSuccessorWithoutContentLeavesChangePrepared = all {
    sound, s.w == 2, s.last == MemberTookOver, s.memberFrames,
    s.holders == primaryAndMember, not(s.memberContent), not(commitRecorded),
  }
  /// The exchange never carried the content to the member, so it holds the
  /// bytes from the caller's retry.
  def witnessSuccessorCommitsAfterContentReachesIt = all {
    sound, s.w == 2, s.last == CommittedBySuccessor, s.holders == primaryAndMember,
    not(s.memberMessage), s.receipts == primaryAndMember,
  }
  def witnessSuccessorWithoutContentCommitsOnOtherHolders = all {
    sound, s.last == CommittedBySuccessor, not(s.memberContent),
    s.receipts == primaryAndOutside, unconfirmedHolders(s) == memberOnly,
  }
  def witnessSuccessorThatDroppedItselfStoresContentLaterWithoutReceipt = all {
    sound, s.committedBySuccessor, s.last == SuccessorStoredContent,
    not(s.receipts.member),
  }
  // Negative controls: each broken mode reaches the state its rule excludes.
  def witnessBrokenCommitWithoutHolderLacksACopy =
    s.mode == CommitWithoutHolder and committed and holdersWithContent(s).count() < s.w
  def witnessBrokenCountedAcknowledgementLacksACopy = all {
    s.mode == CountAcknowledgementAsContent, s.w == 2, s.committedByPrimary,
    s.holders == primaryAndMember, not(s.memberContent),
  }
  def witnessBrokenAbortAfterSendIsCommittedBySuccessor =
    s.mode == AbortAfterSend and s.aborted and s.committedBySuccessor
  def witnessBrokenRecordUnconfirmedReceiptNamesHolderWithoutContent = all {
    s.mode == RecordUnconfirmedReceipt, commitRecorded,
    not(s.receipts.within(holdersWithContent(s))),
  }
  def witnessBrokenSelfConfirmWithoutContentLacksACopy = all {
    s.mode == SelfConfirmWithoutContent, s.committedBySuccessor,
    holdersWithContent(s).count() < s.w,
  }
  def witnessBrokenLateReceiptWithoutConfirmationNamesHolderWithoutContent = all {
    s.mode == RecordLateReceiptWithoutConfirmation, commitRecorded,
    s.commitReceipts.within(holdersWithContent(s)),
    not(s.receipts.within(holdersWithContent(s))),
  }
}
