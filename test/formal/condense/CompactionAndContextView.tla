---- MODULE CompactionAndContextView ----
EXTENDS Naturals, FiniteSets

\* Boundary 4: Remote-Compaction + Context-Compaction + Context-View cross-extension lifecycle
\* Source mapping:
\*   - src/remote-compaction/runtime.ts (invalidate L297, session_before_compact L518-791)
\*   - src/context-compaction/runtime.ts (attempted latch L65/109/121, compactionToolRetention L161-165)
\*   - extensions/tool-search.ts (pendingKeepTools L167, session_compact L466)
\*   - src/context-view/capture.ts (CompactionGuard L69-83, setImmediate publish vs attachWireSummary L301-364)

CONSTANTS
    GuardOwnedPendingAndGen,     \* RC-1: check version===generation before remote call, own pending in catch (if pending===controller), recheck remote & !remote lifecycle
    GuardCompactionGuardOrder,   \* CV-1: track compaction_start/before_compact BEFORE async remote/text compaction runs
    GuardSyncSnapshotAndEpoch,   \* CV-2: publish snapshot synchronously (or match captureId/sessionEpoch) & cancel on session_start/shutdown
    GuardAttemptedAndRetention   \* CC-1: only latch attempted on real non-abort/non-busy failure, clear pendingKeepTools on session_compact_failed

VARIABLES
    \* Shared session / model state
    sessionEpoch,           \* 1..2 (session_start/shutdown)
    modelGen,               \* 1..2 (model_select invalidation)
    isRemoteModel,          \* BOOLEAN

    \* Remote-compaction state (src/remote-compaction/runtime.ts)
    rc1PC,                  \* "idle" | "await_waits" | "remote_call" | "post_call" | "done"
    rc1SnapRemote,          \* BOOLEAN
    rc1SnapGen,             \* 0..2
    rc2Active,              \* BOOLEAN (newer portableProjection or compaction owning pending=2)
    pendingOwner,           \* 0 | 1 | 2
    rc2AbortedByRc1,        \* BOOLEAN: rc1 catch unconditionally aborted rc2's pending controller!
    wastedStaleRemoteCall,  \* BOOLEAN: rc1 fired remote call AFTER model_select invalidated it
    desyncedRemoteFallback, \* BOOLEAN: model switched mid-waits desyncing rc1SnapRemote from isRemoteModel

    \* Context-compaction + tool-search retention state
    ccPC,                   \* "idle" | "summarizing" | "emitted_retention" | "aborted" | "done"
    attemptedLatched,       \* BOOLEAN
    retryAutoBlocked,       \* BOOLEAN: subsequent auto-compaction silently cancelled due to premature attempted latch
    pendingKeepTools,       \* BOOLEAN
    leakedKeepTools,        \* BOOLEAN: compaction failed/aborted after emitting retention, leaking into next compaction

    \* Context-View capture & CompactionGuard state
    compactionGuardActive,  \* BOOLEAN (CompactionGuard.active)
    guardBlindDuringCompact,\* BOOLEAN: observed compactionGuardActive=FALSE while compaction is running!
    storeSnapEpoch,         \* 0 | 1 | 2 (0 = cleared/empty)
    storeSnapTurn,          \* 0 | 1 | 2
    storeWireTurn,          \* 0 | 1 | 2 (wire summary attached to latest snapshot)
    queuedPublishEpoch,     \* 0 | 1 (pending setImmediate publish from turn 1)
    wireMismatchedOrLost,   \* BOOLEAN: wire summary attached to wrong turn or overwritten by delayed setImmediate
    zombieSnapshotRevived   \* BOOLEAN: delayed setImmediate published epoch-1 snapshot AFTER session_start cleared store

vars == <<sessionEpoch, modelGen, isRemoteModel,
          rc1PC, rc1SnapRemote, rc1SnapGen, rc2Active, pendingOwner,
          rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
          ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
          compactionGuardActive, guardBlindDuringCompact,
          storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
          wireMismatchedOrLost, zombieSnapshotRevived>>

TypeOK ==
    /\ sessionEpoch \in {1, 2}
    /\ modelGen \in {1, 2}
    /\ isRemoteModel \in BOOLEAN
    /\ rc1PC \in {"idle", "await_waits", "remote_call", "post_call", "done"}
    /\ rc1SnapRemote \in BOOLEAN
    /\ rc1SnapGen \in 0..2
    /\ rc2Active \in BOOLEAN
    /\ pendingOwner \in {0, 1, 2}
    /\ rc2AbortedByRc1 \in BOOLEAN
    /\ wastedStaleRemoteCall \in BOOLEAN
    /\ desyncedRemoteFallback \in BOOLEAN
    /\ ccPC \in {"idle", "summarizing", "emitted_retention", "aborted", "done"}
    /\ attemptedLatched \in BOOLEAN
    /\ retryAutoBlocked \in BOOLEAN
    /\ pendingKeepTools \in BOOLEAN
    /\ leakedKeepTools \in BOOLEAN
    /\ compactionGuardActive \in BOOLEAN
    /\ guardBlindDuringCompact \in BOOLEAN
    /\ storeSnapEpoch \in 0..2
    /\ storeSnapTurn \in 0..2
    /\ storeWireTurn \in 0..2
    /\ queuedPublishEpoch \in 0..1
    /\ wireMismatchedOrLost \in BOOLEAN
    /\ zombieSnapshotRevived \in BOOLEAN

Init ==
    /\ sessionEpoch = 1
    /\ modelGen = 1
    /\ isRemoteModel = TRUE
    /\ rc1PC = "idle"
    /\ rc1SnapRemote = TRUE
    /\ rc1SnapGen = 0
    /\ rc2Active = FALSE
    /\ pendingOwner = 0
    /\ rc2AbortedByRc1 = FALSE
    /\ wastedStaleRemoteCall = FALSE
    /\ desyncedRemoteFallback = FALSE
    /\ ccPC = "idle"
    /\ attemptedLatched = FALSE
    /\ retryAutoBlocked = FALSE
    /\ pendingKeepTools = FALSE
    /\ leakedKeepTools = FALSE
    /\ compactionGuardActive = FALSE
    /\ guardBlindDuringCompact = FALSE
    /\ storeSnapEpoch = 0
    /\ storeSnapTurn = 0
    /\ storeWireTurn = 0
    /\ queuedPublishEpoch = 0
    /\ wireMismatchedOrLost = FALSE
    /\ zombieSnapshotRevived = FALSE

\* ========================
\* A. Remote-Compaction lifecycle (src/remote-compaction/runtime.ts:518-791)
\* ========================

RC1_BeginWaits ==
    /\ sessionEpoch = 1
    /\ rc1PC = "idle"
    /\ ccPC = "idle"
    /\ rc1PC' = "await_waits"
    /\ rc1SnapRemote' = isRemoteModel
    \* Note: runtime.ts:519 captures remote BEFORE await waits, version=generation AFTER waits (L531)
    /\ compactionGuardActive' = IF GuardCompactionGuardOrder THEN TRUE ELSE compactionGuardActive
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1SnapGen, rc2Active, pendingOwner,
                   rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   guardBlindDuringCompact, storeSnapEpoch, storeSnapTurn, storeWireTurn,
                   queuedPublishEpoch, wireMismatchedOrLost, zombieSnapshotRevived>>

\* User switches model mid-compaction (model_select runs in-place without aborting compaction!)
ModelSelectSwitch ==
    /\ modelGen = 1
    /\ (rc1PC \in {"await_waits", "remote_call"})
    /\ modelGen' = 2
    /\ isRemoteModel' = FALSE
    \* invalidate() aborts pending if installed
    /\ pendingOwner' = IF pendingOwner = 1 THEN 0 ELSE pendingOwner
    /\ UNCHANGED <<sessionEpoch, rc1PC, rc1SnapRemote, rc1SnapGen, rc2Active,
                   rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

RC1_FinishWaitsAndStartRemote ==
    /\ rc1PC = "await_waits"
    /\ LET effectiveRemote == IF GuardOwnedPendingAndGen THEN isRemoteModel ELSE rc1SnapRemote IN
       IF GuardOwnedPendingAndGen /\ (~effectiveRemote \/ modelGen # 1)
       THEN /\ rc1PC' = "done"
            /\ compactionGuardActive' = FALSE
            /\ UNCHANGED <<rc1SnapGen, pendingOwner, wastedStaleRemoteCall, desyncedRemoteFallback>>
       ELSE IF ~effectiveRemote
            THEN /\ rc1PC' = "done"
                 /\ compactionGuardActive' = FALSE
                 /\ desyncedRemoteFallback' = (effectiveRemote # isRemoteModel)
                 /\ UNCHANGED <<rc1SnapGen, pendingOwner, wastedStaleRemoteCall>>
            ELSE /\ rc1PC' = "remote_call"
                 /\ rc1SnapGen' = modelGen
                 /\ pendingOwner' = 1
                 /\ desyncedRemoteFallback' = (effectiveRemote # isRemoteModel)
                 /\ wastedStaleRemoteCall' = (modelGen # 1)
                 /\ UNCHANGED compactionGuardActive
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1SnapRemote, rc2Active,
                   rc2AbortedByRc1, ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   guardBlindDuringCompact, storeSnapEpoch, storeSnapTurn, storeWireTurn,
                   queuedPublishEpoch, wireMismatchedOrLost, zombieSnapshotRevived>>

\* RC1 finishes streamSimple, clears pending=undefined at L739, enters post-call resolveRequest (L754)
RC1_EnterPostCall ==
    /\ rc1PC = "remote_call"
    /\ rc1PC' = "post_call"
    /\ pendingOwner' = IF pendingOwner = 1 THEN 0 ELSE pendingOwner
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1SnapRemote, rc1SnapGen, rc2Active,
                   rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* Another operation (portableProjection) starts and installs pendingOwner = 2 while RC1 is in post_call!
RC2_InstallPending ==
    /\ rc1PC = "post_call"
    /\ ~rc2Active
    /\ pendingOwner = 0
    /\ rc2Active' = TRUE
    /\ pendingOwner' = 2
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* RC1 fails post-call check (L757 version !== generation) and enters catch (L775)
RC1_FailIntoCatch ==
    /\ rc1PC = "post_call"
    /\ rc1PC' = "done"
    /\ compactionGuardActive' = FALSE
    /\ IF GuardOwnedPendingAndGen
       THEN \* Only abort/clear if pending === controller1
            /\ pendingOwner' = IF pendingOwner = 1 THEN 0 ELSE pendingOwner
            /\ UNCHANGED rc2AbortedByRc1
       ELSE \* Bug RC-1 (L775): unconditional pending?.abort(); pending = undefined; kills RC2!
            /\ rc2AbortedByRc1' = (pendingOwner = 2)
            /\ pendingOwner' = 0
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1SnapRemote, rc1SnapGen, rc2Active,
                   wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   guardBlindDuringCompact, storeSnapEpoch, storeSnapTurn, storeWireTurn,
                   queuedPublishEpoch, wireMismatchedOrLost, zombieSnapshotRevived>>

RC2_Complete ==
    /\ rc2Active
    /\ rc2Active' = FALSE
    /\ pendingOwner' = IF pendingOwner = 2 THEN 0 ELSE pendingOwner
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* Context-View queries CompactionGuard.isCompacting() while RC1 is actively compacting
ContextViewCheckCompactionGuard ==
    /\ rc1PC \in {"await_waits", "remote_call"}
    /\ ~guardBlindDuringCompact
    /\ guardBlindDuringCompact' = ~compactionGuardActive
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, storeSnapEpoch, storeSnapTurn, storeWireTurn,
                   queuedPublishEpoch, wireMismatchedOrLost, zombieSnapshotRevived>>

\* ========================
\* B. Context-Compaction + tool-search retention (src/context-compaction/runtime.ts:109-165)
\* ========================

CC_StartAutoSummarize ==
    /\ sessionEpoch = 1
    /\ rc1PC = "idle"
    /\ ccPC = "idle"
    /\ ccPC' = "summarizing"
    \* Bug CC-1 (L121): latches attempted BEFORE summarize() runs!
    /\ attemptedLatched' = IF GuardAttemptedAndRetention THEN FALSE ELSE TRUE
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* Summarize succeeds, emits compactionToolRetention (L162), then compaction aborts before appendCompaction
CC_EmitRetentionThenAbort ==
    /\ ccPC = "summarizing"
    /\ ccPC' = "aborted"
    /\ pendingKeepTools' = IF GuardAttemptedAndRetention THEN FALSE ELSE TRUE
    /\ leakedKeepTools' = ~GuardAttemptedAndRetention
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   attemptedLatched, retryAutoBlocked,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* Subsequent auto-compaction trigger after prior abort
CC_RetryAutoCompact ==
    /\ ccPC = "aborted"
    /\ ccPC' = "done"
    /\ retryAutoBlocked' = attemptedLatched
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   attemptedLatched, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, storeWireTurn, queuedPublishEpoch,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* ========================
\* C. Context-View SnapshotStore setImmediate vs onProviderRequestPrepared (capture.ts:301-364)
\* ========================

\* Turn 1 fires context_with_system (capture.ts:301-335)
CV_ContextWithSystem ==
    /\ sessionEpoch = 1
    /\ storeSnapTurn = 0
    /\ queuedPublishEpoch = 0
    /\ IF GuardSyncSnapshotAndEpoch
       THEN \* Fixed: publishes snapshot metadata synchronously so attachWireSummary binds immediately,
            \* while deferred diff enrichment still carries epoch=1 and checks epoch on flush!
            /\ storeSnapEpoch' = 1
            /\ storeSnapTurn' = 1
            /\ queuedPublishEpoch' = 1
       ELSE \* Bug CV-2: whole store.publish deferred via setImmediate -> attachWireSummary misses it!
            /\ queuedPublishEpoch' = 1
            /\ UNCHANGED <<storeSnapEpoch, storeSnapTurn>>
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeWireTurn, wireMismatchedOrLost, zombieSnapshotRevived>>

\* Synchronous onProviderRequestPrepared fires BEFORE setImmediate!
CV_AttachWireSummary ==
    /\ sessionEpoch = 1
    /\ (storeSnapTurn = 1 \/ queuedPublishEpoch = 1)
    /\ storeWireTurn = 0
    /\ IF storeSnapEpoch = 1 /\ storeSnapTurn = 1
       THEN /\ storeWireTurn' = 1
            /\ UNCHANGED wireMismatchedOrLost
       ELSE \* store.latest is still undefined because setImmediate hasn't run -> wire summary dropped!
            /\ wireMismatchedOrLost' = TRUE
            /\ UNCHANGED storeWireTurn
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeSnapEpoch, storeSnapTurn, queuedPublishEpoch, zombieSnapshotRevived>>

\* session_start / session_shutdown clears SnapshotStore
CV_SessionReset ==
    /\ sessionEpoch = 1
    /\ (storeSnapTurn = 1 \/ queuedPublishEpoch = 1)
    /\ sessionEpoch' = 2
    /\ storeSnapEpoch' = 0
    /\ storeSnapTurn' = 0
    /\ storeWireTurn' = 0
    /\ queuedPublishEpoch' = IF GuardSyncSnapshotAndEpoch THEN 0 ELSE queuedPublishEpoch
    /\ UNCHANGED <<modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   wireMismatchedOrLost, zombieSnapshotRevived>>

\* Queued setImmediate fires (possibly AFTER session reset!)
CV_FlushSetImmediate ==
    /\ queuedPublishEpoch = 1
    /\ queuedPublishEpoch' = 0
    /\ IF GuardSyncSnapshotAndEpoch /\ sessionEpoch # 1
       THEN UNCHANGED <<storeSnapEpoch, storeSnapTurn, zombieSnapshotRevived>>
       ELSE /\ storeSnapEpoch' = 1
            /\ storeSnapTurn' = 1
            /\ zombieSnapshotRevived' = (sessionEpoch # 1)
    /\ UNCHANGED <<sessionEpoch, modelGen, isRemoteModel, rc1PC, rc1SnapRemote, rc1SnapGen,
                   rc2Active, pendingOwner, rc2AbortedByRc1, wastedStaleRemoteCall, desyncedRemoteFallback,
                   ccPC, attemptedLatched, retryAutoBlocked, pendingKeepTools, leakedKeepTools,
                   compactionGuardActive, guardBlindDuringCompact,
                   storeWireTurn, wireMismatchedOrLost>>

Quiescent ==
    /\ rc1PC \in {"idle", "done"}
    /\ ~rc2Active
    /\ ccPC \in {"idle", "done"}
    /\ queuedPublishEpoch = 0

StutterWhenQuiescent ==
    /\ Quiescent
    /\ UNCHANGED vars

Next ==
    \/ RC1_BeginWaits
    \/ ModelSelectSwitch
    \/ RC1_FinishWaitsAndStartRemote
    \/ RC1_EnterPostCall
    \/ RC2_InstallPending
    \/ RC1_FailIntoCatch
    \/ RC2_Complete
    \/ ContextViewCheckCompactionGuard
    \/ CC_StartAutoSummarize
    \/ CC_EmitRetentionThenAbort
    \/ CC_RetryAutoCompact
    \/ CV_ContextWithSystem
    \/ CV_AttachWireSummary
    \/ CV_SessionReset
    \/ CV_FlushSetImmediate
    \/ StutterWhenQuiescent

Fairness ==
    /\ WF_vars(RC1_FinishWaitsAndStartRemote)
    /\ WF_vars(RC1_EnterPostCall)
    /\ WF_vars(RC1_FailIntoCatch)
    /\ WF_vars(RC2_Complete)
    /\ WF_vars(CC_EmitRetentionThenAbort)
    /\ WF_vars(CC_RetryAutoCompact)
    /\ WF_vars(CV_FlushSetImmediate)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ========================
\* Safety Invariants
\* ========================

NoCrossOpPendingAbort ==
    ~rc2AbortedByRc1

NoWastedStaleRemoteCall ==
    ~wastedStaleRemoteCall

NoDesyncedRemoteFallback ==
    ~desyncedRemoteFallback

CompactionGuardVisibleDuringCompaction ==
    ~guardBlindDuringCompact

NoLostOrMismatchedWireSummary ==
    ~wireMismatchedOrLost

NoZombieSnapshotAfterReset ==
    ~zombieSnapshotRevived

NoPrematureAutoCompactSuppression ==
    ~retryAutoBlocked

NoLeakedToolRetention ==
    ~leakedKeepTools

Safety ==
    /\ TypeOK
    /\ NoCrossOpPendingAbort
    /\ NoWastedStaleRemoteCall
    /\ NoDesyncedRemoteFallback
    /\ CompactionGuardVisibleDuringCompaction
    /\ NoLostOrMismatchedWireSummary
    /\ NoZombieSnapshotAfterReset
    /\ NoPrematureAutoCompactSuppression
    /\ NoLeakedToolRetention

\* ========================
\* Liveness Properties
\* ========================

EventuallyConverges ==
    <>(rc1PC \in {"idle", "done"} /\ ~rc2Active /\ pendingOwner = 0 /\ ~compactionGuardActive /\ ccPC \in {"idle", "done"} /\ queuedPublishEpoch = 0)

Liveness == EventuallyConverges
====
