module ProposalWorkflow {
  type ProposalStatus = Draft | PendingReview | Accepted | Rejected | Superseded | Discarded
  type VerificationStatus = Unverified | Pass | Fail
  type Author = Ai | Human
  type AnnotationStatus = Open | Resolved
  type ErrorCode = NoError | StaleReference | ValidationFailed | PolicyDenied | Unsupported
  type ExportStatus = NoExport | PendingApproval | ExportSucceeded
  type LocalExecution = { job: str, host: str }

  type Document = {
    subtitleStartMs: int,
    subtitleText: str,
    gainDb: int,
    truePeakTenths: int,
    lufsTenths: int,
    clips: List[str],
    captionsVisible: bool,
    yellowCaption: bool,
    portrait: bool,
  }

  type Proposal = {
    id: int,
    baseRevision: int,
    expectedDigest: int,
    status: ProposalStatus,
    verification: VerificationStatus,
    proposedDoc: Document,
    linkedAnnotations: Set[int],
    rejectReason: str,
    valid: bool,
    beforeTruePeakTenths: int,
    afterTruePeakTenths: int,
    beforeLufsTenths: int,
    afterLufsTenths: int,
    onsetDeltaMs: int,
  }

  type Annotation = {
    id: int,
    target: str,
    comment: str,
    attachedContext: bool,
    status: AnnotationStatus,
    baseRevision: int,
  }

  type HistoryEntry = {
    revision: int,
    author: Author,
    viaPipeline: bool,
    summary: str,
  }

  type State = {
    revision: int,
    prevRevision: int,
    digest: int,
    committed: Document,
    prevCommitted: Document,
    proposals: List[Proposal],
    annotations: List[Annotation],
    history: List[HistoryEntry],
    prevHistoryLen: int,
    allowVideoFrames: bool,
    externalPayload: Set[str],
    prevPayload: Set[str],
    localJobs: Set[LocalExecution],
    formatVersion: int,
    rollbackRequiresConfirm: bool,
    rollbackOfRevision: int,
    lastLocalJobStatus: str,
    exportStatus: ExportStatus,
    exportLockedRevision: int,
    lastEvent: str,
    lastError: ErrorCode,
    ticks: int,
  }

  var state: State

  // accept_proposal is absent from mcpTools; only the check UI invokes acceptViaUi.
  pure val mcpTools = Set(
    "inspect_project_state",
    "read_timeline_window",
    "read_transcription",
    "inspect_video_frame",
    "measure_audio_loudness",
    "analyze_waveform_and_speech",
    "read_annotations",
    "propose_edits",
    "update_proposal",
    "discard_proposal",
    "propose_rollback",
    "run_local_media_job",
    "request_export",
    "verify_proposal",
    "compare_proposal_frames",
    "submit_proposal_for_review",
    "get_review_status"
  )

  pure val localJobKinds = Set("transcription", "speaker-identification", "audio-separation")
  pure val rawMediaKinds = Set("raw-video", "raw-audio")

  pure val initialDoc: Document = {
    subtitleStartMs: 12500,
    subtitleText: "boss-battle",
    gainDb: 0,
    truePeakTenths: 6,
    lufsTenths: -114,
    clips: [],
    captionsVisible: false,
    yellowCaption: false,
    portrait: false,
  }

  pure def docDigest(doc: Document, rev: int): int =
    rev * 1000 + doc.subtitleStartMs + doc.gainDb * 17 + doc.clips.length() * 31
      + (if (doc.yellowCaption) 3 else 0) + (if (doc.portrait) 5 else 0)
      + (if (doc.subtitleText == "boss-part1") 7 else if (doc.subtitleText == "boss-start") 11 else 0)

  pure def replaceProposal(proposals: List[Proposal], idx: int, updated: Proposal): List[Proposal] =
    proposals.replaceAt(idx, updated)

  pure def markSuperseded(proposals: List[Proposal], acceptedId: int): List[Proposal] =
    proposals.foldl([], (acc, p) =>
      if (p.id != acceptedId and (p.status == Draft or p.status == PendingReview))
        acc.append({ ...p, status: Superseded })
      else
        acc.append(p)
    )

  pure def resolveAnnotations(annotations: List[Annotation], ids: Set[int]): List[Annotation] =
    annotations.foldl([], (acc, a) =>
      if (ids.contains(a.id)) acc.append({ ...a, status: Resolved }) else acc.append(a)
    )

  action init = state' = {
    revision: 1,
    prevRevision: 1,
    digest: docDigest(initialDoc, 1),
    committed: initialDoc,
    prevCommitted: initialDoc,
    proposals: [],
    annotations: [],
    history: [],
    prevHistoryLen: 0,
    allowVideoFrames: false,
    externalPayload: Set(),
    prevPayload: Set(),
    localJobs: Set(),
    formatVersion: 3,
    rollbackRequiresConfirm: false,
    rollbackOfRevision: 0,
    lastLocalJobStatus: "",
    exportStatus: NoExport,
    exportLockedRevision: 0,
    lastEvent: "init",
    lastError: NoError,
    ticks: 0,
  }

  action advance(nextState, event, err) = state' = {
    ...nextState,
    prevRevision: state.revision,
    prevCommitted: state.committed,
    prevHistoryLen: state.history.length(),
    prevPayload: state.externalPayload,
    lastEvent: event,
    lastError: err,
    ticks: state.ticks + 1,
  }

  action addAnnotation(target, comment) = all {
    state.annotations.length() < 3,
    val nextId = state.annotations.length() + 1
    val ann = {
      id: nextId,
      target: target,
      comment: comment,
      attachedContext: true,
      status: Open,
      baseRevision: state.revision,
    }
    advance({ ...state, annotations: state.annotations.append(ann) }, "annotate", NoError),
  }

  action perceiveObservation(kind) = all {
    not(rawMediaKinds.contains(kind)),
    if (kind == "video-frame" and not(state.allowVideoFrames))
      advance(state, "perceive_frame", PolicyDenied)
    else
      advance({ ...state, externalPayload: state.externalPayload.union(Set(kind)) }, "perceive", NoError),
  }

  action setFramePolicy(allow) =
    advance({ ...state, allowVideoFrames: allow }, "policy", NoError)

  action proposeEdits(
    baseRev,
    expectedDig,
    proposedDoc,
    linkedAnns,
    valid
  ) = all {
    state.proposals.length() < 3,
    if (not(valid))
      advance(state, "propose", ValidationFailed)
    else if (baseRev != state.revision or expectedDig != state.digest)
      advance(state, "propose", StaleReference)
    else {
      val nextId = state.proposals.length() + 1
      val proposal = {
        id: nextId,
        baseRevision: baseRev,
        expectedDigest: expectedDig,
        status: Draft,
        verification: Unverified,
        proposedDoc: proposedDoc,
        linkedAnnotations: linkedAnns,
        rejectReason: "",
        valid: true,
        beforeTruePeakTenths: state.committed.truePeakTenths,
        afterTruePeakTenths: proposedDoc.truePeakTenths,
        beforeLufsTenths: state.committed.lufsTenths,
        afterLufsTenths: proposedDoc.lufsTenths,
        onsetDeltaMs: -20,
      }
      advance({ ...state, proposals: state.proposals.append(proposal) }, "propose", NoError)
    }
  }

  action verifyProposal(idx, passed) = all {
    idx >= 0 and idx < state.proposals.length(),
    state.proposals[idx].status == Draft,
    val p = state.proposals[idx]
    val updated = { ...p, verification: if (passed) Pass else Fail }
    advance({ ...state, proposals: replaceProposal(state.proposals, idx, updated) }, "verify", NoError),
  }

  action submitForReview(idx) = all {
    idx >= 0 and idx < state.proposals.length(),
    state.proposals[idx].status == Draft,
    state.proposals[idx].verification == Pass,
    val p = state.proposals[idx]
    val updated = { ...p, status: PendingReview }
    advance({ ...state, proposals: replaceProposal(state.proposals, idx, updated) }, "submit", NoError),
  }

  action acceptViaUi(idx) = all {
    idx >= 0 and idx < state.proposals.length(),
    state.proposals[idx].status == PendingReview,
    state.proposals[idx].verification == Pass,
    val p = state.proposals[idx]
    if (p.baseRevision != state.revision or p.expectedDigest != state.digest) {
      val stale = { ...p, status: Superseded }
      advance({ ...state, proposals: replaceProposal(state.proposals, idx, stale) }, "accept", StaleReference)
    } else {
      val nextRev = state.revision + 1
      val nextDigest = docDigest(p.proposedDoc, nextRev)
      val accepted = { ...p, status: Accepted }
      val nextProposals = markSuperseded(replaceProposal(state.proposals, idx, accepted), p.id)
      val nextAnnotations = resolveAnnotations(state.annotations, p.linkedAnnotations)
      val entry = { revision: nextRev, author: Ai, viaPipeline: true, summary: "accept-proposal" }
      advance({
        ...state,
        revision: nextRev,
        digest: nextDigest,
        committed: p.proposedDoc,
        proposals: nextProposals,
        annotations: nextAnnotations,
        history: state.history.append(entry),
      }, "accept", NoError)
    }
  }

  action rejectViaUi(idx, reason) = all {
    idx >= 0 and idx < state.proposals.length(),
    state.proposals[idx].status == PendingReview,
    val p = state.proposals[idx]
    val updated = { ...p, status: Rejected, rejectReason: reason }
    advance({ ...state, proposals: replaceProposal(state.proposals, idx, updated) }, "reject", NoError),
  }

  action discardProposal(idx) = all {
    idx >= 0 and idx < state.proposals.length(),
    state.proposals[idx].status == Draft or state.proposals[idx].status == PendingReview,
    val p = state.proposals[idx]
    val updated = { ...p, status: Discarded }
    advance({ ...state, proposals: replaceProposal(state.proposals, idx, updated) }, "discard", NoError),
  }

  action humanDirectEdit(nextDoc, summary) = all {
    state.history.length() < 4,
    val nextRev = state.revision + 1
    val nextDigest = docDigest(nextDoc, nextRev)
    val entry = { revision: nextRev, author: Human, viaPipeline: true, summary: summary }
    advance({
      ...state,
      revision: nextRev,
      digest: nextDigest,
      committed: nextDoc,
      history: state.history.append(entry),
    }, "human_edit", NoError),
  }

  action runLocalMediaJob(job) = all {
    localJobKinds.contains(job),
    val exec = { job: job, host: "local-pc" }
    advance({ ...state, localJobs: state.localJobs.union(Set(exec)) }, "local_job", NoError),
  }

  action migrateLegacyProject(fromVersion) = all {
    fromVersion == 1 or fromVersion == 2,
    advance({ ...state, formatVersion: 3 }, "migrate", NoError),
  }

  action inspectRollbackDependency(hasDependents) =
    advance({ ...state, rollbackRequiresConfirm: hasDependents }, "rollback_inspect", NoError)

  action proposeIndependentRollback(targetRev, rolledBackDoc) = all {
    state.proposals.length() < 3,
    val nextId = state.proposals.length() + 1
    val proposal = {
      id: nextId,
      baseRevision: state.revision,
      expectedDigest: state.digest,
      status: Draft,
      verification: Unverified,
      proposedDoc: rolledBackDoc,
      linkedAnnotations: Set(),
      rejectReason: "",
      valid: true,
      beforeTruePeakTenths: state.committed.truePeakTenths,
      afterTruePeakTenths: rolledBackDoc.truePeakTenths,
      beforeLufsTenths: state.committed.lufsTenths,
      afterLufsTenths: rolledBackDoc.lufsTenths,
      onsetDeltaMs: 0,
    }
    advance({
      ...state,
      proposals: state.proposals.append(proposal),
      rollbackOfRevision: targetRev,
    }, "propose_rollback", NoError),
  }

  action runLocalTranscribeJob(overlapPolicy, hasEditedConflict) =
    if (overlapPolicy == "ask" and hasEditedConflict)
      advance({ ...state, lastLocalJobStatus: "needs_conflict_resolution" }, "local_job", NoError)
    else {
      val exec = { job: "transcription", host: "local-pc" }
      advance({
        ...state,
        localJobs: state.localJobs.union(Set(exec)),
        lastLocalJobStatus: "succeeded",
      }, "local_job", NoError)
    }

  action requestUnsupportedAudioSeparation =
    advance({ ...state, lastLocalJobStatus: "unsupported" }, "local_job", Unsupported)

  action requestExport(targetIsProposal, committedRev) =
    if (targetIsProposal or committedRev != state.revision)
      advance(state, "request_export", ValidationFailed)
    else
      advance({
        ...state,
        exportStatus: PendingApproval,
        exportLockedRevision: committedRev,
      }, "request_export", NoError)

  action approveExportViaUi = all {
    state.exportStatus == PendingApproval,
    advance({ ...state, exportStatus: ExportSucceeded }, "approve_export", NoError),
  }

  action step = if (state.ticks >= 5) state' = state else any {
    addAnnotation("sub_104", "too-early"),
    perceiveObservation("video-frame"),
    perceiveObservation("waveform-onset"),
    setFramePolicy(true),
    setFramePolicy(false),
    proposeEdits(
      state.revision,
      state.digest,
      { ...state.committed, subtitleText: "boss-start" },
      Set(1),
      true
    ),
    proposeEdits(
      state.revision,
      state.digest,
      { ...state.committed, gainDb: 99 },
      Set(),
      false
    ),
    verifyProposal(0, true),
    submitForReview(0),
    acceptViaUi(0),
    rejectViaUi(0, "still-early"),
    discardProposal(0),
    humanDirectEdit({ ...state.committed, subtitleText: "boss-part1" }, "manual-caption"),
    runLocalMediaJob("transcription"),
    runLocalMediaJob("speaker-identification"),
    runLocalMediaJob("audio-separation"),
    migrateLegacyProject(1),
    migrateLegacyProject(2),
    inspectRollbackDependency(true),
    runLocalTranscribeJob("ask", true),
    runLocalTranscribeJob("keep_edited_subtitles", true),
    requestUnsupportedAudioSeparation,
    requestExport(true, state.revision),
    requestExport(false, state.revision),
    approveExportViaUi,
  }

  val workflowRules = all {
    not(mcpTools.contains("accept_proposal")),
    state.revision >= state.prevRevision,
    state.revision <= state.prevRevision + 1,
    (state.lastEvent != "accept" and state.lastEvent != "human_edit") implies all {
      state.revision == state.prevRevision,
      state.committed == state.prevCommitted,
    },
    (state.lastError == StaleReference or state.lastError == ValidationFailed or state.lastError == PolicyDenied) implies all {
      state.revision == state.prevRevision,
      state.committed == state.prevCommitted,
    },
    (state.lastEvent == "accept" and state.lastError == NoError) implies all {
      state.revision == state.prevRevision + 1,
      state.history.length() == state.prevHistoryLen + 1,
    },
    state.history.foldl(true, (ok, entry) => ok and entry.viaPipeline),
    state.externalPayload.intersect(rawMediaKinds) == Set(),
    (state.lastEvent == "perceive_frame" and not(state.allowVideoFrames)) implies all {
      state.lastError == PolicyDenied,
      state.externalPayload == state.prevPayload,
    },
    state.localJobs.forall(exec => exec.host == "local-pc" and localJobKinds.contains(exec.job)),
    (state.lastEvent == "local_job") implies (state.externalPayload == state.prevPayload),
    state.proposals.foldl(true, (ok, p) =>
      ok and ((p.status == Accepted) implies (p.verification == Pass and p.valid))
    ),
  }

  // BDD: mcp-editing.feature:6
  run subtitleAnnotationToAcceptTest = init
    .then(addAnnotation("sub_104", "start-too-early"))
    .expect(state.annotations.length() == 1 and state.annotations[0].attachedContext and state.annotations[0].status == Open)
    .then(perceiveObservation("waveform-onset"))
    .then(proposeEdits(1, state.digest, { ...state.committed, subtitleStartMs: 12520 }, Set(1), true))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .expect(state.proposals[0].status == PendingReview and state.proposals[0].onsetDeltaMs == -20)
    .then(acceptViaUi(0))
    .expect(
      state.revision == 2
        and state.committed.subtitleStartMs == 12520
        and state.history.length() == 1
        and state.annotations[0].status == Resolved
    )

  // BDD: mcp-editing.feature:18
  run waveformClippingGainVerifyTest = init
    .then(addAnnotation("track_voice_a:12.5-13.6", "voice-clipping"))
    .expect(state.annotations[0].attachedContext)
    .then(perceiveObservation("audio-loudness"))
    .then(proposeEdits(
      1,
      state.digest,
      { ...state.committed, gainDb: -3, truePeakTenths: -11, lufsTenths: -136 },
      Set(1),
      true
    ))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .expect(
      state.proposals[0].beforeTruePeakTenths == 6
        and state.proposals[0].afterTruePeakTenths == -11
        and state.proposals[0].afterTruePeakTenths < -3
    )
    .then(acceptViaUi(0))
    .expect(state.revision == 2 and state.committed.gainDb == -3 and state.committed.truePeakTenths == -11)

  // BDD: mcp-editing.feature:27
  run normalizeLufsVerifyTest = init
    .then(perceiveObservation("audio-loudness"))
    .then(proposeEdits(
      1,
      state.digest,
      { ...state.committed, gainDb: -2, lufsTenths: -140, truePeakTenths: -10 },
      Set(),
      true
    ))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .expect(
      state.proposals[0].status == PendingReview
        and state.proposals[0].verification == Pass
        and state.proposals[0].afterLufsTenths == -140
        and state.proposals[0].afterTruePeakTenths <= -10
    )

  // BDD: mcp-editing.feature:36 [44]
  run nudgeForwardTest = init
    .then(humanDirectEdit({ ...state.committed, subtitleStartMs: 12600 }, "nudge+0.10"))
    .expect(
      state.revision == 2
        and state.committed.subtitleStartMs == 12600
        and state.history.length() == 1
        and state.history[0].author == Human
        and state.history[0].viaPipeline
    )

  // BDD: mcp-editing.feature:36 [45]
  run nudgeBackwardTest = init
    .then(humanDirectEdit({ ...state.committed, subtitleStartMs: 12400 }, "nudge-0.10"))
    .expect(
      state.revision == 2
        and state.committed.subtitleStartMs == 12400
        and state.history.length() == 1
        and state.history[0].author == Human
        and state.history[0].viaPipeline
    )

  // BDD: mcp-editing.feature:47
  run staleReferenceRejectedTest = init
    .then(proposeEdits(1, state.digest, { ...state.committed, subtitleText: "boss-start" }, Set(), true))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(humanDirectEdit({ ...state.committed, subtitleText: "boss-part1" }, "manual-caption"))
    .expect(state.revision == 2 and state.committed.subtitleText == "boss-part1")
    .then(acceptViaUi(0))
    .expect(
      state.lastError == StaleReference
        and state.revision == 2
        and state.committed.subtitleText == "boss-part1"
    )

  // BDD: mcp-editing.feature:55
  run acceptOnlyViaUiBoundaryTest = init
    .then(proposeEdits(1, state.digest, { ...state.committed, subtitleText: "boss-start" }, Set(), true))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .expect(not(mcpTools.contains("accept_proposal")) and state.proposals[0].status == PendingReview)
    .then(acceptViaUi(0))
    .expect(
      state.revision == 2
        and state.proposals[0].status == Accepted
        and state.history.length() == 1
    )

  // BDD: mcp-editing.feature:62
  run rejectAndReannotateTest = init
    .then(proposeEdits(1, state.digest, { ...state.committed, subtitleStartMs: 12520 }, Set(), true))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(rejectViaUi(0, "still-slightly-early"))
    .expect(
      state.proposals[0].status == Rejected
        and state.revision == 1
        and state.committed == initialDoc
    )
    .then(addAnnotation("sub_104", "delay-by-0.1s"))
    .expect(
      state.annotations.length() == 1
        and state.annotations[0].status == Open
        and state.annotations[0].comment == "delay-by-0.1s"
        and state.annotations[0].target == "sub_104"
    )

  // BDD: mcp-editing.feature:70 [80]
  run mcpBossCutTest = init
    .then(perceiveObservation("transcription"))
    .then(proposeEdits(1, state.digest, { ...state.committed, clips: ["boss"] }, Set(), true))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(acceptViaUi(0))
    .expect(state.revision == 2 and state.committed.clips == ["boss"])

  // BDD: mcp-editing.feature:70 [81]
  run mcpTwoHighlightsTest = init
    .then(perceiveObservation("transcription"))
    .then(proposeEdits(1, state.digest, { ...state.committed, clips: ["boss", "highlight"] }, Set(), true))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(acceptViaUi(0))
    .expect(state.revision == 2 and state.committed.clips == ["boss", "highlight"])

  // BDD: mcp-editing.feature:70 [82]
  run mcpTrimWaitingTest = init
    .then(perceiveObservation("waveform-onset"))
    .then(proposeEdits(
      1,
      state.digest,
      { ...state.committed, clips: ["boss", "highlight"], captionsVisible: true },
      Set(),
      true
    ))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(acceptViaUi(0))
    .expect(state.revision == 2 and state.committed.clips == ["boss", "highlight"] and state.committed.captionsVisible)

  // BDD: mcp-editing.feature:70 [83]
  run mcpPortraitYellowCaptionTest = init
    .then(setFramePolicy(true))
    .then(perceiveObservation("video-frame"))
    .then(proposeEdits(
      1,
      state.digest,
      { ...state.committed, portrait: true, yellowCaption: true },
      Set(),
      true
    ))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(acceptViaUi(0))
    .expect(state.revision == 2 and state.committed.portrait and state.committed.yellowCaption)

  // BDD: mcp-editing.feature:85
  run atomicValidationFailedTest = init
    .then(proposeEdits(
      1,
      state.digest,
      { ...state.committed, clips: ["boss"], gainDb: 99 },
      Set(),
      false
    ))
    .expect(
      state.lastError == ValidationFailed
        and state.revision == 1
        and state.committed == initialDoc
        and state.proposals.length() == 0
    )

  // BDD: mcp-editing.feature:91
  run policyDeniedFrameTest = init
    .then(perceiveObservation("video-frame"))
    .expect(
      state.lastError == PolicyDenied
        and not(state.externalPayload.contains("video-frame"))
        and state.revision == 1
        and state.committed == initialDoc
    )

  // BDD: mcp-editing.feature:98
  run localMediaJobsStayLocalTest = init
    .then(runLocalMediaJob("transcription"))
    .then(runLocalMediaJob("speaker-identification"))
    .then(runLocalMediaJob("audio-separation"))
    .expect(
      state.localJobs.size() == 3
        and state.localJobs.forall(exec => exec.host == "local-pc")
        and state.externalPayload == Set()
    )

  // BDD: mcp-editing.feature:104
  run legacyV1V2AutoMigrationTest = init
    .then(migrateLegacyProject(1))
    .expect(state.formatVersion == 3)
    .then(migrateLegacyProject(2))
    .expect(state.formatVersion == 3 and state.revision == 1)

  // BDD: mcp-editing.feature:110
  run multiClipRippleDeleteTest = init
    .then(proposeEdits(
      1,
      state.digest,
      { ...state.committed, clips: ["clip_h1", "clip_h2"], subtitleStartMs: 1300 },
      Set(),
      true
    ))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(acceptViaUi(0))
    .expect(
      state.revision == 2
        and state.committed.clips == ["clip_h1", "clip_h2"]
        and state.committed.subtitleStartMs == 1300
        and state.history.length() == 1
    )

  // BDD: mcp-editing.feature:116
  run dependencyAwareRollbackTest = init
    .then(humanDirectEdit({ ...state.committed, clips: ["clip_a"] }, "add-clip"))
    .then(humanDirectEdit({ ...state.committed, clips: ["clip_a_trimmed"] }, "trim-clip"))
    .then(humanDirectEdit({ ...state.committed, subtitleText: "boss-part1" }, "independent-sub"))
    .then(inspectRollbackDependency(true))
    .expect(state.rollbackRequiresConfirm)
    .then(proposeIndependentRollback(3, { ...state.committed, clips: ["clip_a"] }))
    .then(verifyProposal(0, true))
    .then(submitForReview(0))
    .then(acceptViaUi(0))
    .expect(
      state.revision == 5
        and state.committed.clips == ["clip_a"]
        and state.committed.subtitleText == "boss-part1"
        and state.rollbackOfRevision == 3
    )

  // BDD: mcp-editing.feature:123
  run localTranscribeConflictAndUnsupportedSeparationTest = init
    .then(runLocalTranscribeJob("ask", true))
    .expect(state.lastLocalJobStatus == "needs_conflict_resolution")
    .then(runLocalTranscribeJob("keep_edited_subtitles", true))
    .expect(state.lastLocalJobStatus == "succeeded" and state.externalPayload == Set())
    .then(requestUnsupportedAudioSeparation)
    .expect(state.lastError == Unsupported and state.lastLocalJobStatus == "unsupported")

  // BDD: mcp-editing.feature:130
  run exportCommittedApprovalFlowTest = init
    .then(proposeEdits(1, state.digest, { ...state.committed, subtitleText: "boss-start" }, Set(), true))
    .then(requestExport(true, 1))
    .expect(state.lastError == ValidationFailed and state.exportStatus == NoExport)
    .then(requestExport(false, 1))
    .expect(state.exportStatus == PendingApproval and state.exportLockedRevision == 1)
    .then(approveExportViaUi)
    .expect(state.exportStatus == ExportSucceeded and state.exportLockedRevision == 1)
}
