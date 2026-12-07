---- MODULE BtwSideSessionLifecycle ----
EXTENDS Naturals, FiniteSets

\* Boundary 3: BTW Side-Chat & Native BtwBridge concurrency seams
\* Source mapping:
\*   - src/btw/runtime.ts (disposeSideSession L328-344, restoreThread L358-382,
\*     summarizeThread/injectSummaryIntoMain L521-608, runBtwPrompt L640-671)
\*   - src/tui-host/metis-bridges/btw.ts (restoreThread L197-206, runPrompt L332-375,
\*     handoffToMain L433-448, ensureSideSession L527-552, disposeSideSession L622-633)

CONSTANTS
    GuardClearPendingBeforeDispose, \* Fix 4.1: clear pending=null BEFORE await disposeSideSession() in restoreThread
    GuardSummaryBranchEpoch,        \* Fix 4.2: track/abort summarizeThread & recheck branch/generation before injecting & resetThread
    GuardDetachSideBeforeAbort,     \* Fix 4.3: null activeSide synchronously BEFORE await side.abort() in disposeSideSession
    GuardUnregisterOwnedOp          \* Fix 4.4: only unregister own op handle (if this.unregisterOp === myOp) in runPrompt finally

VARIABLES
    branchId,               \* 1..2 (session_tree switches branch 1 -> 2)
    branch1Entries,         \* 0..2
    branch2CorruptEntries,  \* 0..2 (old branch 1 aborted BTW entry or stale summary persisted onto branch 2!)
    branch2WipedByStale,    \* BOOLEAN (branch 2's fresh BTW thread wiped by stale handoff resetThread!)
    branch2ThreadHasItem,   \* BOOLEAN (branch 2 has its own legitimate BTW item)

    \* Side-session lifecycle (BtwBridge & TUI runtime)
    sideId,                 \* 0 = none, 1 = side1, 2 = side2
    side1State,             \* "none" | "live" | "aborting" | "disposed"
    side2State,             \* "none" | "live" | "disposed"
    usedDisposedSide,       \* BOOLEAN: Run 2 acquired dying side1 while side1State="aborting", then disposed under it!

    \* Pending prompt runs (Run 1 on branch 1, Run 2 after restoreThread on branch 2)
    pendingRun,             \* 0 | 1 | 2
    run1PC,                 \* "idle" | "streaming" | "aborted_settling" | "done"
    run2PC,                 \* "idle" | "streaming" | "done"
    run2Side,               \* 0 | 1 | 2
    registeredCancelOp,     \* 0 | 1 | 2 (host cancel handle)
    run2CancelStolen,       \* BOOLEAN: Run 1's finally unregistered Run 2's cancel handle!

    \* restoreThread in-flight state (TUI runtime.ts:358-364)
    restorePC,              \* "idle" | "disposing" | "done"

    \* summarizeThread / handoffToMain in-flight state
    summaryPC,              \* "idle" | "summarizing" | "done"
    summarySnapBranch       \* 0..2

vars == <<branchId, branch1Entries, branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem,
          sideId, side1State, side2State, usedDisposedSide,
          pendingRun, run1PC, run2PC, run2Side, registeredCancelOp, run2CancelStolen,
          restorePC, summaryPC, summarySnapBranch>>

TypeOK ==
    /\ branchId \in {1, 2}
    /\ branch1Entries \in 0..2
    /\ branch2CorruptEntries \in 0..2
    /\ branch2WipedByStale \in BOOLEAN
    /\ branch2ThreadHasItem \in BOOLEAN
    /\ sideId \in {0, 1, 2}
    /\ side1State \in {"none", "live", "aborting", "disposed"}
    /\ side2State \in {"none", "live", "disposed"}
    /\ usedDisposedSide \in BOOLEAN
    /\ pendingRun \in {0, 1, 2}
    /\ run1PC \in {"idle", "streaming", "aborted_settling", "done"}
    /\ run2PC \in {"idle", "streaming", "done"}
    /\ run2Side \in {0, 1, 2}
    /\ registeredCancelOp \in {0, 1, 2}
    /\ run2CancelStolen \in BOOLEAN
    /\ restorePC \in {"idle", "disposing", "done"}
    /\ summaryPC \in {"idle", "summarizing", "done"}
    /\ summarySnapBranch \in 0..2

Init ==
    /\ branchId = 1
    /\ branch1Entries = 1
    /\ branch2CorruptEntries = 0
    /\ branch2WipedByStale = FALSE
    /\ branch2ThreadHasItem = FALSE
    /\ sideId = 1
    /\ side1State = "live"
    /\ side2State = "none"
    /\ usedDisposedSide = FALSE
    /\ pendingRun = 0
    /\ run1PC = "idle"
    /\ run2PC = "idle"
    /\ run2Side = 0
    /\ registeredCancelOp = 0
    /\ run2CancelStolen = FALSE
    /\ restorePC = "idle"
    /\ summaryPC = "idle"
    /\ summarySnapBranch = 0

\* 1. Start BTW prompt Run 1 on Branch 1
StartRun1 ==
    /\ branchId = 1
    /\ side1State = "live"
    /\ run1PC = "idle"
    /\ summaryPC = "idle"
    /\ pendingRun' = 1
    /\ run1PC' = "streaming"
    /\ registeredCancelOp' = 1
    /\ UNCHANGED <<branchId, branch1Entries, branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem,
                   sideId, side1State, side2State, usedDisposedSide,
                   run2PC, run2Side, run2CancelStolen, restorePC, summaryPC, summarySnapBranch>>

\* 2. Start summarizeThread / handoffToMain on Branch 1
StartSummarize ==
    /\ branchId = 1
    /\ run1PC = "idle"
    /\ summaryPC = "idle"
    /\ summaryPC' = "summarizing"
    /\ summarySnapBranch' = 1
    /\ UNCHANGED <<branchId, branch1Entries, branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem,
                   sideId, side1State, side2State, usedDisposedSide,
                   pendingRun, run1PC, run2PC, run2Side, registeredCancelOp, run2CancelStolen, restorePC>>

\* 3. User switches branch 1 -> 2 (session_tree fires AFTER leaf already moved to branch 2!)
\*    restoreThread starts disposeSideSession() (await side1.abort())
SwitchBranchTo2_StartRestore ==
    /\ branchId = 1
    /\ (run1PC = "streaming" \/ summaryPC = "summarizing")
    /\ branchId' = 2
    /\ branch2ThreadHasItem' = TRUE
    /\ restorePC' = "disposing"
    /\ side1State' = IF side1State = "live" THEN "aborting" ELSE side1State
    \* Fix 4.3: detach activeSide synchronously BEFORE await abort()
    /\ sideId' = IF GuardDetachSideBeforeAbort THEN 0 ELSE sideId
    \* Fix 4.1: clear pendingRun synchronously BEFORE await disposeSideSession()
    /\ pendingRun' = IF GuardClearPendingBeforeDispose THEN 0 ELSE pendingRun
    /\ registeredCancelOp' = IF GuardClearPendingBeforeDispose THEN 0 ELSE registeredCancelOp
    /\ run1PC' = IF run1PC = "streaming" THEN "aborted_settling" ELSE run1PC
    /\ UNCHANGED <<branch1Entries, branch2CorruptEntries, branch2WipedByStale,
                   side2State, usedDisposedSide, run2PC, run2Side, run2CancelStolen,
                   summaryPC, summarySnapBranch>>

\* 4. Run 1's awaited prompt() settles after abort (either BEFORE or AFTER restoreThread finishes!)
Run1Settle ==
    /\ run1PC = "aborted_settling"
    /\ run1PC' = "done"
    \* Bug 4.1 (runtime.ts:654-665): if pendingRun is still 1 (restoreThread hasn't cleared it yet!), appends aborted entry to branchId (2)!
    /\ branch2CorruptEntries' =
         IF pendingRun = 1 /\ branchId = 2 /\ branch2CorruptEntries < 2
         THEN branch2CorruptEntries + 1
         ELSE branch2CorruptEntries
    /\ pendingRun' = IF pendingRun = 1 THEN 0 ELSE pendingRun
    \* Bug 4.4 (btw.ts:363-364): finally unconditionally clears registeredCancelOp BEFORE checking pendingRun === run!
    /\ IF GuardUnregisterOwnedOp
       THEN /\ registeredCancelOp' = IF registeredCancelOp = 1 THEN 0 ELSE registeredCancelOp
            /\ UNCHANGED run2CancelStolen
       ELSE /\ run2CancelStolen' = (registeredCancelOp = 2)
            /\ registeredCancelOp' = 0
    /\ UNCHANGED <<branchId, branch1Entries, branch2WipedByStale, branch2ThreadHasItem,
                   sideId, side1State, side2State, usedDisposedSide,
                   run2PC, run2Side, restorePC, summaryPC, summarySnapBranch>>

\* 5. Run 2 starts on Branch 2 (e.g. BtwBridge.restoreThread didn't await disposeSideSession!)
StartRun2OnBranch2 ==
    /\ branchId = 2
    /\ run2PC = "idle"
    /\ (restorePC = "done" \/ (restorePC = "disposing" /\ pendingRun = 0))
    /\ run2PC' = "streaming"
    /\ pendingRun' = 2
    /\ registeredCancelOp' = 2
    \* Bug 4.3 (btw.ts:530-535): if sideId is still 1 (aborting!), ensureSideSession hands dying side1 to Run 2!
    /\ IF sideId = 1
       THEN /\ run2Side' = 1
            /\ UNCHANGED <<sideId, side2State>>
       ELSE /\ run2Side' = 2
            /\ sideId' = 2
            /\ side2State' = "live"
    /\ UNCHANGED <<branchId, branch1Entries, branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem,
                   side1State, usedDisposedSide, run1PC, run2CancelStolen,
                   restorePC, summaryPC, summarySnapBranch>>

\* 6. disposeSideSession() completes abort & runs finally { side1.dispose(); if (activeSide === side1) activeSide = null; }
FinishDisposeSide1 ==
    /\ restorePC = "disposing"
    /\ restorePC' = "done"
    /\ side1State' = "disposed"
    /\ sideId' = IF sideId = 1 THEN 0 ELSE sideId
    \* If Run 2 is currently streaming on side1, disposing side1 pulls the rug out from under Run 2!
    /\ usedDisposedSide' = (run2PC = "streaming" /\ run2Side = 1)
    /\ pendingRun' = IF pendingRun = 1 THEN 0 ELSE pendingRun
    /\ UNCHANGED <<branchId, branch1Entries, branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem,
                   side2State, run1PC, run2PC, run2Side, registeredCancelOp, run2CancelStolen,
                   summaryPC, summarySnapBranch>>

\* 7. Run 2 finishes streaming on Branch 2
FinishRun2 ==
    /\ run2PC = "streaming"
    /\ run2PC' = "done"
    /\ pendingRun' = IF pendingRun = 2 THEN 0 ELSE pendingRun
    /\ registeredCancelOp' = IF registeredCancelOp = 2 THEN 0 ELSE registeredCancelOp
    /\ UNCHANGED <<branchId, branch1Entries, branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem,
                   sideId, side1State, side2State, usedDisposedSide,
                   run1PC, run2Side, run2CancelStolen, restorePC, summaryPC, summarySnapBranch>>

\* 8. summarizeThread completes and attempts injectSummaryIntoMain + resetThread
FinishSummarize ==
    /\ summaryPC = "summarizing"
    /\ summaryPC' = "done"
    /\ IF GuardSummaryBranchEpoch /\ branchId # summarySnapBranch
       THEN UNCHANGED <<branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem>>
       ELSE IF branchId # summarySnapBranch
            THEN \* Bug 4.2: injects Branch 1 summary into Branch 2 and wipes Branch 2's BTW thread!
                 /\ branch2CorruptEntries' = IF branch2CorruptEntries < 2 THEN branch2CorruptEntries + 1 ELSE branch2CorruptEntries
                 /\ branch2WipedByStale' = branch2ThreadHasItem
                 /\ branch2ThreadHasItem' = FALSE
            ELSE UNCHANGED <<branch2CorruptEntries, branch2WipedByStale, branch2ThreadHasItem>>
    /\ UNCHANGED <<branchId, branch1Entries, sideId, side1State, side2State, usedDisposedSide,
                   pendingRun, run1PC, run2PC, run2Side, registeredCancelOp, run2CancelStolen,
                   restorePC, summarySnapBranch>>

Quiescent ==
    /\ run1PC \in {"idle", "done"}
    /\ run2PC \in {"idle", "done"}
    /\ restorePC \in {"idle", "done"}
    /\ summaryPC \in {"idle", "done"}

StutterWhenQuiescent ==
    /\ Quiescent
    /\ UNCHANGED vars

Next ==
    \/ StartRun1
    \/ StartSummarize
    \/ SwitchBranchTo2_StartRestore
    \/ Run1Settle
    \/ StartRun2OnBranch2
    \/ FinishDisposeSide1
    \/ FinishRun2
    \/ FinishSummarize
    \/ StutterWhenQuiescent

Fairness ==
    /\ WF_vars(Run1Settle)
    /\ WF_vars(FinishDisposeSide1)
    /\ WF_vars(FinishRun2)
    /\ WF_vars(FinishSummarize)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ========================
\* Safety Invariants
\* ========================

NoCrossBranchBtwCorruption ==
    branch2CorruptEntries = 0

NoStaleSummaryWipesNewBranch ==
    ~branch2WipedByStale

NoUseAfterDisposeSideSession ==
    ~usedDisposedSide

NoStolenCancelHandle ==
    ~run2CancelStolen

Safety ==
    /\ TypeOK
    /\ NoCrossBranchBtwCorruption
    /\ NoStaleSummaryWipesNewBranch
    /\ NoUseAfterDisposeSideSession
    /\ NoStolenCancelHandle

\* ========================
\* Liveness Properties
\* ========================

EventuallyQuiescent ==
    <>(run1PC \in {"idle", "done"} /\ run2PC \in {"idle", "done"} /\ restorePC \in {"idle", "done"} /\ summaryPC \in {"idle", "done"} /\ pendingRun = 0 /\ registeredCancelOp = 0)

Liveness == EventuallyQuiescent
====
