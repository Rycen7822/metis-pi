---- MODULE GoalBridgeLifecycle ----
EXTENDS Naturals, FiniteSets

\* Boundary 2: Goal v2 + Native-UI GoalBridge + extensions/goal.ts lazy wrapper
\* Source mapping:
\*   - src/goal/runtime.ts (agent_start L1158-1178, agent_end L1527-1539,
\*     runSupervisorJudge L1682-1824, pauseAfterAbort L1826-1837, agent_settled L1899-1903)
\*   - src/tui-host/metis-bridges/goal.ts (beginOperation L204-224, onSessionTransition L276-287)
\*   - src/tui-host/host-server.ts (cancelAllPending + bridges.onSessionTransition L1203-1205)
\*   - extensions/goal.ts (ensureInitialized L235-259, session_shutdown L376-383)

CONSTANTS
    GuardPauseAfterAbortEpoch,    \* G1: capture & recheck goalId/revision/session across await ctx.ui.confirm
    GuardTransitionNotEscape,     \* G2: distinguish session_transition cancel reason from user Esc in GoalBridge & runSupervisorJudge
    GuardJudgeTurnGenAndOrder,    \* G3: include turnGeneration in judgeIsCurrent, abort old judge on agent_start, & register new judgeAbort AFTER existing.abort()
    GuardBillOnlyCurrentJudge,    \* G4: check judgeIsCurrent & !aborted before state.accountUsage() at runtime.ts:1751
    GuardLazyInitResetOnShutdown  \* G6: reset initPromise=undefined if session_shutdown increments generation during loadGoalModule()

VARIABLES
    \* Session & goal state
    sessionId,              \* 1..2 (session switch 1 -> 2)
    goalStatus,             \* "active" | "paused" | "budgetLimited" | "done"
    goalRevision,           \* 1..2
    turnGen,                \* 1..2
    tokensUsed,             \* 0..2 (budget = 2)
    nextContSession,        \* 0 = none, 1 or 2 = session where /goal __continue_ was queued
    falseEscPausedS1,       \* BOOLEAN: Session 1 falsely persisted "paused (Esc)" due to session transition
    staleVerdictApplied,    \* BOOLEAN: Judge verdict from turn 1 applied during turn 2
    wrongBudgetBill,        \* BOOLEAN: Aborted/stale Judge billed tokens & triggered budgetLimited
    spuriousContOnNewSess,  \* BOOLEAN: pauseAfterAbort queued continuation onto Session 2

    \* pauseAfterAbort confirm modal state
    confirmPC,              \* "idle" | "awaiting" | "done"
    confirmSnapSess,        \* 0..2
    confirmSnapRev,         \* 0..2
    confirmResult,          \* "none" | "false_cancel" | "true"

    \* Native-UI transition two-phase ordering (host-server.ts:1203-1205)
    transitionPhase,        \* "none" | "notified_bridges" | "switched"

    \* Judge state (models two overlapping turns/judges: j1, j2)
    j1State,                \* "idle" | "running" | "aborted_esc" | "aborted_sys" | "settled"
    j1TurnGen,              \* 0..2
    j1SnapRev,              \* 0..2
    j2State,                \* "idle" | "running" | "aborted_esc" | "settled"
    j2KilledByOwnBegin,     \* BOOLEAN: G3 native-UI bug where judgeAbort=ac2 before existing.abort() kills ac2!
    activeJudgeSlot,        \* 0 | 1 | 2 (singleton judgeAbort variable)

    \* extensions/goal.ts lazy loader state
    lazyGen,                \* 1..2
    lazyPC,                 \* "unloaded" | "loading" | "ready" | "wedged"
    lazyStartGen            \* 0..2

vars == <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
          falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
          confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
          j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
          lazyGen, lazyPC, lazyStartGen>>

TypeOK ==
    /\ sessionId \in {1, 2}
    /\ goalStatus \in {"active", "paused", "budgetLimited", "done"}
    /\ goalRevision \in {1, 2}
    /\ turnGen \in {1, 2}
    /\ tokensUsed \in 0..2
    /\ nextContSession \in {0, 1, 2}
    /\ falseEscPausedS1 \in BOOLEAN
    /\ staleVerdictApplied \in BOOLEAN
    /\ wrongBudgetBill \in BOOLEAN
    /\ spuriousContOnNewSess \in BOOLEAN
    /\ confirmPC \in {"idle", "awaiting", "done"}
    /\ confirmSnapSess \in 0..2
    /\ confirmSnapRev \in 0..2
    /\ confirmResult \in {"none", "false_cancel", "true"}
    /\ transitionPhase \in {"none", "notified_bridges", "switched"}
    /\ j1State \in {"idle", "running", "aborted_esc", "aborted_sys", "settled"}
    /\ j1TurnGen \in 0..2
    /\ j1SnapRev \in 0..2
    /\ j2State \in {"idle", "running", "aborted_esc", "settled"}
    /\ j2KilledByOwnBegin \in BOOLEAN
    /\ activeJudgeSlot \in {0, 1, 2}
    /\ lazyGen \in {1, 2}
    /\ lazyPC \in {"unloaded", "loading", "ready", "wedged"}
    /\ lazyStartGen \in 0..2

Init ==
    /\ sessionId = 1
    /\ goalStatus = "active"
    /\ goalRevision = 1
    /\ turnGen = 1
    /\ tokensUsed = 1          \* 1 token away from budget limit (2)
    /\ nextContSession = 0
    /\ falseEscPausedS1 = FALSE
    /\ staleVerdictApplied = FALSE
    /\ wrongBudgetBill = FALSE
    /\ spuriousContOnNewSess = FALSE
    /\ confirmPC = "idle"
    /\ confirmSnapSess = 0
    /\ confirmSnapRev = 0
    /\ confirmResult = "none"
    /\ transitionPhase = "none"
    /\ j1State = "idle"
    /\ j1TurnGen = 0
    /\ j1SnapRev = 0
    /\ j2State = "idle"
    /\ j2KilledByOwnBegin = FALSE
    /\ activeJudgeSlot = 0
    /\ lazyGen = 1
    /\ lazyPC = "unloaded"
    /\ lazyStartGen = 0

\* --- Lazy loader lifecycle (extensions/goal.ts:235-259, 376-383) ---
LazyStartLoad ==
    /\ lazyPC = "unloaded"
    /\ lazyPC' = "loading"
    /\ lazyStartGen' = lazyGen
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot, lazyGen>>

LazyFinishLoad ==
    /\ lazyPC = "loading"
    /\ IF lazyGen = lazyStartGen
       THEN lazyPC' = "ready"
       ELSE \* session_shutdown happened mid-load!
            \* Without GuardLazyInitResetOnShutdown, initPromise is never cleared -> permanently wedged!
            lazyPC' = IF GuardLazyInitResetOnShutdown THEN "unloaded" ELSE "wedged"
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyStartGen>>

\* --- Turn 1 aborts and enters pauseAfterAbort (runtime.ts:1826-1837) ---
StartPauseAfterAbortConfirm ==
    /\ lazyPC = "ready"
    /\ sessionId = 1
    /\ goalStatus = "active"
    /\ transitionPhase = "none"
    /\ confirmPC = "idle"
    /\ j1State = "idle"
    /\ confirmPC' = "awaiting"
    /\ confirmSnapSess' = sessionId
    /\ confirmSnapRev' = goalRevision
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmResult, transitionPhase,
                   j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyPC, lazyStartGen>>

ResolvePauseAfterAbort ==
    /\ confirmPC = "awaiting"
    /\ confirmResult \in {"false_cancel", "true"}
    /\ confirmPC' = "done"
    /\ LET isCurrent == (sessionId = confirmSnapSess /\ goalRevision = confirmSnapRev /\ goalStatus = "active") IN
       IF GuardPauseAfterAbortEpoch /\ ~isCurrent
       THEN UNCHANGED <<goalStatus, nextContSession, spuriousContOnNewSess>>
       ELSE IF confirmResult = "false_cancel"
            THEN \* agent_settled flushes /goal __continue_!
                 /\ nextContSession' = sessionId
                 /\ spuriousContOnNewSess' = (sessionId # confirmSnapSess)
                 /\ UNCHANGED goalStatus
            ELSE /\ goalStatus' = "paused"
                 /\ UNCHANGED <<nextContSession, spuriousContOnNewSess>>
    /\ UNCHANGED <<sessionId, goalRevision, turnGen, tokensUsed,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill,
                   confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyPC, lazyStartGen>>

\* User directly confirms pause (without transition)
UserDeclineOrConfirmPause ==
    /\ confirmPC = "awaiting"
    /\ confirmResult = "none"
    /\ transitionPhase = "none"
    /\ confirmResult' = "true"
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, transitionPhase,
                   j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyPC, lazyStartGen>>

\* --- Judge 1 lifecycle (runtime.ts:1682-1824) ---
StartJudge1 ==
    /\ lazyPC = "ready"
    /\ sessionId = 1
    /\ goalStatus = "active"
    /\ transitionPhase = "none"
    /\ confirmPC = "idle"
    /\ j1State = "idle"
    /\ j1State' = "running"
    /\ j1TurnGen' = turnGen
    /\ j1SnapRev' = goalRevision
    /\ activeJudgeSlot' = 1
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j2State, j2KilledByOwnBegin, lazyGen, lazyPC, lazyStartGen>>

\* New agent turn starts (e.g. /goal agent-edit or subagent wakeup -> agent_start bumps turnGen, NOT revision/inputGen)
AgentStartTurn2 ==
    /\ lazyPC = "ready"
    /\ sessionId = 1
    /\ transitionPhase = "none"
    /\ turnGen = 1
    /\ j1State = "running"
    /\ turnGen' = 2
    /\ j1State' = IF GuardJudgeTurnGenAndOrder THEN "aborted_sys" ELSE j1State
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyPC, lazyStartGen>>

\* Turn 2 reaches agent_end while Judge 1 is still settling -> starts Judge 2 (runtime.ts:1686-1695)
StartJudge2WhileJ1Running ==
    /\ turnGen = 2
    /\ goalStatus = "active"
    /\ transitionPhase = "none"
    /\ j1State \in {"running", "aborted_sys"}
    /\ j2State = "idle"
    /\ IF GuardJudgeTurnGenAndOrder
       THEN \* Abort existing before assigning judgeAbort = ac2
            /\ j1State' = "aborted_sys"
            /\ j2State' = "running"
            /\ activeJudgeSlot' = 2
            /\ UNCHANGED j2KilledByOwnBegin
       ELSE \* Bug G3: judgeAbort = ac2 assigned BEFORE beginJudgeOperation calls existing.abort() -> kills ac2!
            /\ j1State' = j1State
            /\ j2State' = "aborted_esc"
            /\ activeJudgeSlot' = 2
            /\ j2KilledByOwnBegin' = TRUE
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1TurnGen, j1SnapRev, lazyGen, lazyPC, lazyStartGen>>

\* User edits goal (bumps revision 1 -> 2, aborts judge with system reason)
UserEditGoal ==
    /\ sessionId = 1
    /\ goalStatus = "active"
    /\ transitionPhase = "none"
    /\ goalRevision = 1
    /\ j1State = "running"
    /\ goalRevision' = 2
    /\ j1State' = "aborted_sys"
    /\ UNCHANGED <<sessionId, goalStatus, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyPC, lazyStartGen>>

\* Judge 1 finishes (either normally or after abort)
FinishJudge1 ==
    /\ j1State \in {"running", "aborted_esc", "aborted_sys"}
    /\ j1State' = "settled"
    /\ activeJudgeSlot' = IF activeJudgeSlot = 1 THEN 0 ELSE activeJudgeSlot
    /\ LET isAborted == j1State \in {"aborted_esc", "aborted_sys"}
           isCurrent == /\ goalStatus = "active"
                        /\ goalRevision = j1SnapRev
                        /\ (IF GuardJudgeTurnGenAndOrder THEN turnGen = j1TurnGen ELSE TRUE)
                        /\ (IF GuardTransitionNotEscape THEN transitionPhase = "none" ELSE TRUE)
           willBillStale == (~GuardBillOnlyCurrentJudge) /\ (isAborted \/ ~isCurrent)
       IN
       IF willBillStale
       THEN \* Bug G4 (runtime.ts:1751): bills tokensUsed BEFORE checking aborted/revision -> triggers budgetLimited!
            /\ tokensUsed' = 2
            /\ goalStatus' = "budgetLimited"
            /\ wrongBudgetBill' = TRUE
            /\ UNCHANGED <<falseEscPausedS1, staleVerdictApplied>>
       ELSE IF isAborted
            THEN IF j1State = "aborted_esc" /\ isCurrent
                 THEN /\ goalStatus' = "paused"
                      /\ falseEscPausedS1' = (transitionPhase = "notified_bridges")
                      /\ UNCHANGED <<tokensUsed, staleVerdictApplied, wrongBudgetBill>>
                 ELSE UNCHANGED <<tokensUsed, goalStatus, falseEscPausedS1, staleVerdictApplied, wrongBudgetBill>>
            ELSE IF ~isCurrent
                 THEN UNCHANGED <<tokensUsed, goalStatus, falseEscPausedS1, staleVerdictApplied, wrongBudgetBill>>
                 ELSE \* Normal verdict applied
                      /\ tokensUsed' = 2
                      /\ goalStatus' = "done"
                      /\ staleVerdictApplied' = (turnGen # j1TurnGen)
                      /\ UNCHANGED <<falseEscPausedS1, wrongBudgetBill>>
    /\ UNCHANGED <<sessionId, goalRevision, turnGen, nextContSession, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, lazyGen, lazyPC, lazyStartGen>>

FinishJudge2 ==
    /\ j2State \in {"running", "aborted_esc"}
    /\ j2State' = "settled"
    /\ activeJudgeSlot' = IF activeJudgeSlot = 2 THEN 0 ELSE activeJudgeSlot
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult, transitionPhase,
                   j1State, j1TurnGen, j1SnapRev, j2KilledByOwnBegin, lazyGen, lazyPC, lazyStartGen>>

\* --- Native-UI session switch (two-step: host-server.ts:1203-1204 THEN 1205) ---
\* Step 1: cancelAllPending (resolves confirm -> false) + bridges.onSessionTransition (cancels judge/gates)
NativeTransitionStep1_NotifyBridges ==
    /\ transitionPhase = "none"
    /\ (lazyPC = "loading" \/ confirmPC = "awaiting" \/ j1State = "running")
    /\ transitionPhase' = "notified_bridges"
    /\ confirmResult' = IF confirmPC = "awaiting" THEN "false_cancel" ELSE confirmResult
    \* Bug G2: GoalBridge + runSupervisorJudge hardcode onCancel => abortRunningJudge("escape") regardless of reason!
    /\ j1State' = IF j1State = "running"
                  THEN (IF GuardTransitionNotEscape THEN "aborted_sys" ELSE "aborted_esc")
                  ELSE j1State
    /\ UNCHANGED <<sessionId, goalStatus, goalRevision, turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev,
                   j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyGen, lazyPC, lazyStartGen>>

\* Step 2: session.handleControlOp completes session_shutdown -> session_start (session 2)
NativeTransitionStep2_CompleteSwitch ==
    /\ transitionPhase = "notified_bridges"
    /\ transitionPhase' = "switched"
    /\ sessionId' = 2
    /\ lazyGen' = IF lazyGen = 1 THEN 2 ELSE lazyGen
    /\ goalRevision' = 2
    /\ goalStatus' = "active"   \* New session 2 has its own active goal
    /\ UNCHANGED <<turnGen, tokensUsed, nextContSession,
                   falseEscPausedS1, staleVerdictApplied, wrongBudgetBill, spuriousContOnNewSess,
                   confirmPC, confirmSnapSess, confirmSnapRev, confirmResult,
                   j1State, j1TurnGen, j1SnapRev, j2State, j2KilledByOwnBegin, activeJudgeSlot,
                   lazyPC, lazyStartGen>>

Quiescent ==
    /\ lazyPC \in {"ready", "wedged"}
    /\ confirmPC # "awaiting"
    /\ transitionPhase # "notified_bridges"
    /\ j1State \in {"idle", "settled"}
    /\ j2State \in {"idle", "settled"}

StutterWhenQuiescent ==
    /\ Quiescent
    /\ UNCHANGED vars

Next ==
    \/ LazyStartLoad
    \/ LazyFinishLoad
    \/ StartPauseAfterAbortConfirm
    \/ UserDeclineOrConfirmPause
    \/ ResolvePauseAfterAbort
    \/ StartJudge1
    \/ AgentStartTurn2
    \/ StartJudge2WhileJ1Running
    \/ UserEditGoal
    \/ FinishJudge1
    \/ FinishJudge2
    \/ NativeTransitionStep1_NotifyBridges
    \/ NativeTransitionStep2_CompleteSwitch
    \/ StutterWhenQuiescent

Fairness ==
    /\ WF_vars(LazyStartLoad)
    /\ WF_vars(LazyFinishLoad)
    /\ WF_vars(UserDeclineOrConfirmPause)
    /\ WF_vars(ResolvePauseAfterAbort)
    /\ WF_vars(FinishJudge1)
    /\ WF_vars(FinishJudge2)
    /\ WF_vars(NativeTransitionStep2_CompleteSwitch)

Spec == Init /\ [][Next]_vars /\ Fairness

\* ========================
\* Safety Invariants
\* ========================

NoSpuriousContinuationOnNewSession ==
    ~spuriousContOnNewSess

NoFalseEscPauseOnTransition ==
    ~falseEscPausedS1

NoStaleJudgeVerdictApplied ==
    ~staleVerdictApplied

NoNewJudgeKilledByOwnBegin ==
    ~j2KilledByOwnBegin

NoWrongBudgetBilling ==
    ~wrongBudgetBill

NoLazyInitWedge ==
    lazyPC # "wedged"

Safety ==
    /\ TypeOK
    /\ NoSpuriousContinuationOnNewSession
    /\ NoFalseEscPauseOnTransition
    /\ NoStaleJudgeVerdictApplied
    /\ NoNewJudgeKilledByOwnBegin
    /\ NoWrongBudgetBilling
    /\ NoLazyInitWedge

\* ========================
\* Liveness Properties
\* ========================

EventuallyReady ==
    <>(lazyPC = "ready")

EventuallyConverges ==
    <>(lazyPC = "ready" /\ confirmPC # "awaiting" /\ j1State \in {"idle", "settled"} /\ j2State \in {"idle", "settled"} /\ transitionPhase # "notified_bridges")

Liveness ==
    /\ EventuallyReady
    /\ EventuallyConverges
====
