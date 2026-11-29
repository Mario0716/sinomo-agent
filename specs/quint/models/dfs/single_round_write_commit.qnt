/// Single-round replicated write commit (docs/plans/dfs-single-round-write-commit.md).
///
/// One W=2 write on a shard whose write set is the primary and one member. The
/// primary stores the content, appends a prepared change that names its
/// holders before the others have answered, and sends content and frames in
/// one exchange. The change names the primary and, besides it, the write-set
/// member, a node outside the write set, or both, so it may name more holders
/// than W. The model covers the commit point, the receipts a commit records,
/// success reported before the commit record is durable, a crash of the
/// primary between any two steps, its restart, and takeover by the member.
///
/// The commit point is every write-set member's acknowledgement and W confirmed
/// named holders; it does not wait for the remaining named holders. Whoever
/// commits counts itself only while its own store holds the content. A commit
/// records a receipt for each holder it confirmed and drops the others: its
/// record carries them as unconfirmed, and storing the content afterwards
/// gives them no receipt.
///
/// A restarted primary re-sends the prepared change without the content, so the
/// frames can reach the member alone. The member persists them and refuses its
/// acknowledgement until the content arrives: with the exchange, which the
/// primary then makes again, or with a caller's retry once the member itself
/// serves. A member that takes over before that is a named holder without the
/// content.
///
/// Storage damage, repair of a holder that a commit dropped, holder
/// substitution through a superseding change, content larger than one message
/// and write sets above two members are outside this model. Message loss is
/// represented by a message that is never delivered.
module dfs_single_round_write_commit {
  type Node = Primary | Member | Outside
  /// Negative controls. Every invariant is stated for Sound.
  type Mode = Sound | CommitWithoutHolder | AcknowledgeWithoutContent | AbortAfterSend
    | RecordUnconfirmedReceipt | SelfConfirmWithoutContent
  type Event = Initialized | ContentStored | ChangePrepared | ExchangeSent | ChangeResent
    | MemberStored | MemberStoredFrames | MemberRefused | MemberAcknowledged
    | OutsideStored | OutsideConfirmed
    | CommittedByPrimary | CommitRecordPersisted | AbortedLocally
    | PrimaryCrashed | PrimaryRestarted | MemberTookOver
    | SuccessorStoredContent | CommittedBySuccessor

  /// Content holders a commit needs.
  pure val W: int = 2

  type State = {
    mode: Mode,
    // The holders the prepared change names: the primary and the member, the
    // outside node, or both.
    holders: Set[Node],
    // Durable state.
    primaryContent: bool, primaryPrepare: bool, primaryCommitRecord: bool,
    memberFrames: bool, memberContent: bool, outsideContent: bool,
    aborted: bool,
    // Recorded receipts of the version. The prepared change records the
    // primary's; a commit writes the set atomically and nothing else adds to
    // it.
    receipts: Set[Node],
    // Messages that exist; one that is never delivered is lost. The exchange
    // carries the frames and, for a member the change names, the content. The
    // re-send carries the frames alone.
    memberMessage: bool, memberResend: bool, outsideMessage: bool,
    // Whether the primary started with the prepared change already in its
    // journal, and what it has collected since it last started.
    recovering: bool,
    collecting: bool, memberAcknowledged: bool, memberRefused: bool,
    outsideConfirmed: bool, applied: bool,
    serving: Node, primaryUp: bool,
    success: bool,
    committedByPrimary: bool, committedBySuccessor: bool, recommitted: bool,
    crashes: int, last: Event,
  }

  pure def initial(mode: Mode, holders: Set[Node]): State = {
    mode: mode, holders: holders,
    primaryContent: false, primaryPrepare: false, primaryCommitRecord: false,
    memberFrames: false, memberContent: false, outsideContent: false,
    aborted: false, receipts: Set(),
    memberMessage: false, memberResend: false, outsideMessage: false,
    recovering: false, collecting: false, memberAcknowledged: false, memberRefused: false,
    outsideConfirmed: false, applied: false,
    serving: Primary, primaryUp: true, success: false,
    committedByPrimary: false, committedBySuccessor: false, recommitted: false,
    crashes: 0, last: Initialized,
  }
  var s: State

  pure def holdsContent(x: State, n: Node): bool =
    if (n == Primary) x.primaryContent
    else if (n == Member) x.memberContent
    else x.outsideContent
  /// The named holders that durably hold the content.
  pure def holdersWithContent(x: State): Set[Node] = x.holders.filter(n => holdsContent(x, n))
  pure def primaryServes(x: State): bool = x.serving == Primary and x.primaryUp
  pure def sentToAnyParticipant(x: State): bool =
    x.memberMessage or x.memberResend or x.outsideMessage
  /// The serving primary counts itself while its own store holds the content,
  /// the member by its acknowledgement and the outside holder by its
  /// confirmation.
  pure def confirmedAtPrimary(x: State): Set[Node] = x.holders.filter(n =>
    if (n == Primary) x.primaryContent
    else if (n == Member) x.memberAcknowledged
    else x.outsideConfirmed)
  /// A successor relies on the prepared change for the old primary's holding,
  /// which stored the content before it prepared. It counts itself only while
  /// its own store holds the content and asks a holder outside the write set.
  pure def confirmedAtSuccessor(x: State): Set[Node] = x.holders.filter(n =>
    if (n == Primary) true
    else if (n == Member) x.memberContent or x.mode == SelfConfirmWithoutContent
    else x.outsideConfirmed)
  pure def reachesW(x: State, confirmed: Set[Node]): bool =
    confirmed.size() >= W or x.mode == CommitWithoutHolder
  /// The receipts a commit records: one for each named holder it confirmed.
  pure def recordedBy(x: State, confirmed: Set[Node]): Set[Node] =
    if (x.mode == RecordUnconfirmedReceipt) x.holders else confirmed
  /// The named holders a commit record carries as unconfirmed.
  pure def unconfirmedHolders(x: State): Set[Node] = x.holders.exclude(x.receipts)

  action init = {
    nondet mode = Set(
      Sound, CommitWithoutHolder, AcknowledgeWithoutContent, AbortAfterSend,
      RecordUnconfirmedReceipt, SelfConfirmWithoutContent,
    ).oneOf()
    nondet holders = Set(
      Set(Primary, Member), Set(Primary, Outside), Set(Primary, Member, Outside),
    ).oneOf()
    s' = initial(mode, holders)
  }
  action storeContent = all {
    primaryServes(s), not(s.aborted), not(s.primaryContent),
    s' = s.with("primaryContent", true).with("last", ContentStored),
  }
  action prepare = all {
    primaryServes(s), not(s.aborted), s.primaryContent, not(s.primaryPrepare),
    s' = s.with("primaryPrepare", true).with("receipts", Set(Primary))
      .with("last", ChangePrepared),
  }
  /// The single exchange: the member gets the frames, together with the content
  /// when the change names it, and a named outside holder gets the content. The
  /// primary that prepared the change makes it; a recovering one makes it for a
  /// member that answered that its content is missing.
  action send = all {
    primaryServes(s), not(s.aborted), s.primaryPrepare, not(s.memberMessage),
    if (s.recovering) s.memberRefused else not(s.collecting),
    s' = s.with("collecting", true).with("memberMessage", true)
      .with("outsideMessage", s.outsideMessage or s.holders.contains(Outside))
      .with("last", ExchangeSent),
  }
  /// A restarted primary re-sends the change it still holds. The member's
  /// message carries the frames without the content; a named outside holder is
  /// asked again and sent the content.
  action resend = all {
    primaryServes(s), not(s.aborted), s.recovering, not(s.collecting),
    s' = s.with("collecting", true).with("memberResend", true)
      .with("outsideMessage", s.outsideMessage or s.holders.contains(Outside))
      .with("last", ChangeResent),
  }
  action abortLocally = all {
    primaryServes(s), not(s.aborted), not(s.applied), not(s.success),
    not(sentToAnyParticipant(s)) or s.mode == AbortAfterSend,
    s' = s.with("aborted", true).with("collecting", false).with("last", AbortedLocally),
  }
  /// The exchange arrives: the member stores the content it is named for before
  /// it persists the frames.
  action memberStores = all {
    s.memberMessage,
    not(s.memberFrames) or (s.holders.contains(Member) and not(s.memberContent)),
    s' = s.with("memberFrames", true)
      .with("memberContent", s.holders.contains(Member)).with("last", MemberStored),
  }
  /// The re-sent change arrives: the member persists the frames and gains no
  /// content.
  action memberStoresFrames = all {
    s.memberResend, not(s.memberFrames),
    s' = s.with("memberFrames", true).with("last", MemberStoredFrames),
  }
  /// A member that the change names holds the frames without the content and
  /// answers that the content is missing.
  action memberRefuses = all {
    primaryServes(s), s.collecting, s.memberFrames, not(s.memberAcknowledged),
    s.holders.contains(Member), not(s.memberContent), not(s.memberRefused),
    s' = s.with("memberRefused", true).with("last", MemberRefused),
  }
  action memberAcknowledges = all {
    primaryServes(s), s.collecting, s.memberFrames, not(s.memberAcknowledged),
    s.holders.contains(Member) implies (s.memberContent or s.mode == AcknowledgeWithoutContent),
    s' = s.with("memberAcknowledged", true).with("last", MemberAcknowledged),
  }
  action outsideStores = all {
    s.outsideMessage, not(s.outsideContent),
    s' = s.with("outsideContent", true).with("last", OutsideStored),
  }
  /// Answers whichever primary serves: the original one that is collecting, or
  /// a successor that asks before it commits.
  action outsideConfirms = all {
    s.holders.contains(Outside), s.outsideContent, not(s.outsideConfirmed),
    (primaryServes(s) and s.collecting) or (s.serving == Member and s.memberFrames),
    s' = s.with("outsideConfirmed", true).with("last", OutsideConfirmed),
  }
  action commitAtPrimary = all {
    primaryServes(s), not(s.aborted), s.collecting, s.primaryPrepare, not(s.applied),
    s.memberAcknowledged, reachesW(s, confirmedAtPrimary(s)),
    s' = s.with("applied", true).with("success", true).with("committedByPrimary", true)
      .with("receipts", recordedBy(s, confirmedAtPrimary(s)))
      .with("recommitted", s.recommitted or s.committedByPrimary)
      .with("last", CommittedByPrimary),
  }
  action persistCommitRecord = all {
    primaryServes(s), s.applied, not(s.primaryCommitRecord),
    s' = s.with("primaryCommitRecord", true).with("last", CommitRecordPersisted),
  }
  /// A commit that is applied but not durable is lost with the receipts it
  /// recorded; the prepared change keeps the primary's.
  action crashPrimary = all {
    primaryServes(s), s.crashes < 2,
    s' = s.with("primaryUp", false).with("recovering", false).with("collecting", false)
      .with("memberAcknowledged", false).with("memberRefused", false)
      .with("outsideConfirmed", false).with("applied", false)
      .with("receipts", if (s.primaryCommitRecord or not(s.applied)) s.receipts else Set(Primary))
      .with("crashes", s.crashes + 1).with("last", PrimaryCrashed),
  }
  action restartPrimary = all {
    s.serving == Primary, not(s.primaryUp),
    s' = s.with("primaryUp", true).with("recovering", s.primaryPrepare)
      .with("applied", s.primaryCommitRecord).with("last", PrimaryRestarted),
  }
  action memberTakesOver = all {
    s.serving == Primary, not(s.primaryUp),
    s' = s.with("serving", Member).with("outsideConfirmed", false).with("last", MemberTookOver),
  }
  /// A caller's retry supplies the bytes to a serving member that the change
  /// names.
  action successorStoresContent = all {
    s.serving == Member, s.memberFrames, s.holders.contains(Member), not(s.memberContent),
    s' = s.with("memberContent", true).with("last", SuccessorStoredContent),
  }
  action commitAtSuccessor = all {
    s.serving == Member, s.memberFrames, not(s.committedBySuccessor),
    not(s.aborted) or s.mode == AbortAfterSend,
    reachesW(s, confirmedAtSuccessor(s)),
    s' = s.with("committedBySuccessor", true).with("success", true)
      .with("receipts", recordedBy(s, confirmedAtSuccessor(s)))
      .with("last", CommittedBySuccessor),
  }
  action step = any {
    storeContent, prepare, send, resend, abortLocally, memberStores, memberStoresFrames,
    memberRefuses, memberAcknowledges, outsideStores, outsideConfirms, commitAtPrimary,
    persistCommitRecord, crashPrimary, restartPrimary, memberTakesOver,
    successorStoresContent, commitAtSuccessor,
  }
  /// Coverage-only completion bias; every alternative is an unchanged step action.
  action progress = any {
    storeContent, prepare, send, resend, memberStores, memberStoresFrames, memberRefuses,
    memberAcknowledges, outsideStores, outsideConfirms, commitAtPrimary, commitAtSuccessor,
  }
  /// Coverage-only schedule through unchanged step actions: the primary crashes
  /// on its prepared change, re-sends it after the restart and crashes again, so
  /// the member takes over with the frames alone.
  action framesOnlyTakeover =
    if (primaryServes(s)) {
      if (not(s.primaryPrepare) or (s.collecting and not(s.recovering))) progress
      else if (not(s.recovering)) crashPrimary
      else if (not(s.collecting)) resend
      else if (not(s.memberFrames)) memberStoresFrames
      else crashPrimary
    } else if (s.serving == Primary) {
      if (s.crashes < 2) restartPrimary else memberTakesOver
    } else if (s.holders.contains(Outside) and not(s.outsideConfirmed)) {
      any { outsideStores, outsideConfirms }
    } else any { successorStoresContent, commitAtSuccessor }
  action coverageStep = any { step, progress, framesOnlyTakeover }
}
