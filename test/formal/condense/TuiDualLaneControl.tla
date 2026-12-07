---- MODULE TuiDualLaneControl ----
EXTENDS Integers, Sequences, FiniteSets, TLC

\* Boundary 1: Host <-> Native Rust TUI dual-lane transport & control-plane lifecycle
\* Source mapping:
\*   - src/tui-host/transport.ts (DualLaneScheduler.popNext L810-850)
\*   - native/tui/crates/metis-tui-app/src/ipc.rs (CreditTracker.record_frame L447-475)
\*   - src/tui-host/host-server.ts (emitSessionReplaced L782-801, switch L1203-1218)
\*   - native/tui/crates/metis-tui-app/src/store.rs (awaiting_initial_open L461-475,
\*     SessionReplaced L776-827, Working/compacting_active L991-1059)
\*   - src/tui-host/cli.ts (summarization_retry L1630-1652)
\*   - native/tui/crates/metis-tui-app/src/app/state.rs (pending_prompts L3009-3047, modals.questionnaire L846-872)
\*   - native/tui/crates/metis-tui-app/src/commands/hydrate.rs (handle_control_response L20-70)
\*   - src/tui-host/native-ui-context.ts (cancelAllPending L169-187, openDecisionInternal L249-291)
\*   - src/tui-host/ext-render.ts (openCustomOverlay L1017-1135)

CONSTANTS
    CreditWindow,                 \* e.g. 4 (scaled 256 KiB; 1 unit = 64 KiB) or 8 (1 unit = 32 KiB)
    ReplenishThreshold,           \* e.g. 2 (scaled 64 KiB)
    MaxCreditDrops,               \* 1
    GuardCreditMinGrant,          \* Fix 1a: allow head frame <= window when credit + thresh > window (or eager replenish)
    GuardNoSilentCreditDrop,      \* Fix 1b: retain rustUnacked when control_tx is full instead of zeroing before try_send
    GuardFlushDataOnReplace,      \* Fix 2: drop/fence old-session dataQueue frames on SessionReplaced
    GuardSteerClearsPending,      \* Fix 3: clear Rust pending_prompts on steer/follow_up Response{ok:true} & SessionReplaced
    GuardClearCompactingFlag,     \* Fix 4: clear metis:compaction-active on summarization_retry_finished
    GuardQueueQuestionnaires,     \* Fix 5a: queue/serialize questionnaires instead of overwriting single Option slot
    GuardDismissAndSettleOnSwitch \* Fix 5b: send decision.dismiss & settle ext-render customOverlays in cancelAllPending

VARIABLES
    \* Dual-lane credit protocol
    hostCredit,                 \* 0..CreditWindow
    ctrlQueue,                  \* Seq of frame sizes in {1, CreditWindow}
    wireCtrl,                   \* Seq of in-flight control frame sizes
    rustUnacked,                \* 0..CreditWindow
    creditWire,                 \* Seq of credit grant sizes (Rust -> Host)
    creditBackpressureUsed,     \* 0..MaxCreditDrops (models control_tx momentarily full)
    creditPhase,                \* 0..3 (0=init, 1=enqueued small, 2=enqueued large, 3=enqueued tail)

    \* Session / Control / Modal bridge
    hostSession,                \* 1..2
    rustSession,                \* 1..2
    rustAwaitingOpen,           \* BOOLEAN
    dataQueue,                  \* Seq of session IDs (queued Data-lane frames)
    ctrlReplaceInFlight,        \* BOOLEAN
    rustBleedCount,             \* 0..2
    steerSent,                  \* BOOLEAN
    rustPendingPrompts,         \* 0..1
    branchRetryPhase,           \* "idle" | "running" | "finished"
    rustCompactingFlag,         \* BOOLEAN
    hostPendingQ,               \* Subset of {1, 2}
    rustOpenQ,                  \* Subset of {1, 2}
    rustOrphanedModal,          \* BOOLEAN
    hostCustomOverlay,          \* "idle" | "open" | "settled"
    rustCustomOverlay,          \* BOOLEAN
    qBudget,                    \* 0..2
    switched                    \* BOOLEAN

creditVars == <<hostCredit, ctrlQueue, wireCtrl, rustUnacked, creditWire, creditBackpressureUsed, creditPhase>>
ctrlVars == <<hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
              steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
              hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>
vars == <<creditVars, ctrlVars>>

TypeOK ==
    /\ hostCredit \in 0..CreditWindow
    /\ \A i \in 1..Len(ctrlQueue) : ctrlQueue[i] \in {1, CreditWindow}
    /\ \A i \in 1..Len(wireCtrl) : wireCtrl[i] \in {1, CreditWindow}
    /\ rustUnacked \in 0..CreditWindow
    /\ \A i \in 1..Len(creditWire) : creditWire[i] \in 1..CreditWindow
    /\ creditBackpressureUsed \in 0..MaxCreditDrops
    /\ creditPhase \in 0..3
    /\ hostSession \in {1, 2}
    /\ rustSession \in {1, 2}
    /\ rustAwaitingOpen \in BOOLEAN
    /\ \A i \in 1..Len(dataQueue) : dataQueue[i] \in {1, 2}
    /\ ctrlReplaceInFlight \in BOOLEAN
    /\ rustBleedCount \in 0..2
    /\ steerSent \in BOOLEAN
    /\ rustPendingPrompts \in 0..1
    /\ branchRetryPhase \in {"idle", "running", "finished"}
    /\ rustCompactingFlag \in BOOLEAN
    /\ hostPendingQ \subseteq {1, 2}
    /\ rustOpenQ \subseteq {1, 2}
    /\ rustOrphanedModal \in BOOLEAN
    /\ hostCustomOverlay \in {"idle", "open", "settled"}
    /\ rustCustomOverlay \in BOOLEAN
    /\ qBudget \in 0..2
    /\ switched \in BOOLEAN

Init ==
    /\ hostCredit = CreditWindow
    /\ ctrlQueue = <<>>
    /\ wireCtrl = <<>>
    /\ rustUnacked = 0
    /\ creditWire = <<>>
    /\ creditBackpressureUsed = 0
    /\ creditPhase = 0
    /\ hostSession = 1
    /\ rustSession = 1
    /\ rustAwaitingOpen = FALSE
    /\ dataQueue = <<>>
    /\ ctrlReplaceInFlight = FALSE
    /\ rustBleedCount = 0
    /\ steerSent = FALSE
    /\ rustPendingPrompts = 0
    /\ branchRetryPhase = "idle"
    /\ rustCompactingFlag = FALSE
    /\ hostPendingQ = {}
    /\ rustOpenQ = {}
    /\ rustOrphanedModal = FALSE
    /\ hostCustomOverlay = "idle"
    /\ rustCustomOverlay = FALSE
    /\ qBudget = 0
    /\ switched = FALSE

\* ========================
\* Dual-lane credit flow control (transport.ts:810-850 vs ipc.rs:447-475)
\* ========================

\* Frame 1: small frame (1 < ReplenishThreshold), Frame 2: large frame (CreditWindow), Frame 3: tail frame (1)
EnqueueNextCreditFrame ==
    /\ creditPhase < 3
    /\ Len(ctrlQueue) < 2
    /\ IF creditPhase = 0
       THEN /\ ctrlQueue' = Append(ctrlQueue, 1)
            /\ creditPhase' = 1
       ELSE IF creditPhase = 1
       THEN /\ ctrlQueue' = Append(ctrlQueue, CreditWindow)
            /\ creditPhase' = 2
       ELSE /\ ctrlQueue' = Append(ctrlQueue, 1)
            /\ creditPhase' = 3
    /\ UNCHANGED <<hostCredit, wireCtrl, rustUnacked, creditWire, creditBackpressureUsed, ctrlVars>>

HostPopControl ==
    /\ Len(ctrlQueue) > 0
    /\ LET sz == Head(ctrlQueue) IN
       /\ IF GuardCreditMinGrant
          THEN hostCredit >= sz \/ (hostCredit > 0 /\ hostCredit + ReplenishThreshold > CreditWindow)
          ELSE hostCredit >= sz
       /\ ctrlQueue' = Tail(ctrlQueue)
       /\ hostCredit' = IF hostCredit >= sz THEN hostCredit - sz ELSE 0
       /\ wireCtrl' = Append(wireCtrl, sz)
    /\ UNCHANGED <<rustUnacked, creditWire, creditBackpressureUsed, creditPhase, ctrlVars>>

RustRecvControl ==
    /\ Len(wireCtrl) > 0
    /\ LET sz == Head(wireCtrl)
           total == rustUnacked + sz
           capped == IF total > CreditWindow THEN CreditWindow ELSE total
       IN
       /\ wireCtrl' = Tail(wireCtrl)
       /\ IF total >= ReplenishThreshold
          THEN /\ rustUnacked' = 0
               /\ creditWire' = Append(creditWire, capped)
          ELSE /\ rustUnacked' = capped
               /\ UNCHANGED creditWire
    /\ UNCHANGED <<hostCredit, ctrlQueue, creditBackpressureUsed, creditPhase, ctrlVars>>

\* Models control_tx momentarily full during CreditTracker.record_frame (ipc.rs:453-458)
RustRecvControlBackpressure ==
    /\ creditBackpressureUsed < MaxCreditDrops
    /\ Len(wireCtrl) > 0
    /\ LET sz == Head(wireCtrl)
           total == rustUnacked + sz
           capped == IF total > CreditWindow THEN CreditWindow ELSE total
       IN
       /\ total >= ReplenishThreshold
       /\ wireCtrl' = Tail(wireCtrl)
       /\ creditBackpressureUsed' = creditBackpressureUsed + 1
       /\ IF GuardNoSilentCreditDrop
          THEN \* Fixed: retain unacked bytes when try_send returns Full so a later flush sends them!
               /\ rustUnacked' = capped
               /\ UNCHANGED creditWire
          ELSE \* Bug 1b (ipc.rs:453-454): zeros rustUnacked BEFORE try_send -> grant permanently lost!
               /\ rustUnacked' = 0
               /\ UNCHANGED creditWire
    /\ UNCHANGED <<hostCredit, ctrlQueue, creditPhase, ctrlVars>>

\* Fixed Rust retries sending retained rustUnacked once control_tx drains
RustFlushRetainedCredit ==
    /\ GuardNoSilentCreditDrop
    /\ rustUnacked >= ReplenishThreshold
    /\ creditWire' = Append(creditWire, rustUnacked)
    /\ rustUnacked' = 0
    /\ UNCHANGED <<hostCredit, ctrlQueue, wireCtrl, creditBackpressureUsed, creditPhase, ctrlVars>>

HostApplyCredit ==
    /\ Len(creditWire) > 0
    /\ LET grant == Head(creditWire)
           next == hostCredit + grant
       IN
       /\ hostCredit' = IF next > CreditWindow THEN CreditWindow ELSE next
       /\ creditWire' = Tail(creditWire)
    /\ UNCHANGED <<ctrlQueue, wireCtrl, rustUnacked, creditBackpressureUsed, creditPhase, ctrlVars>>

\* ========================
\* Session switch, Data-lane preemption, Steer, Branch retry, Modal/Overlay bridge
\* ========================

HostQueueS1Data ==
    /\ hostSession = 1
    /\ Len(dataQueue) = 0
    /\ ~switched
    /\ dataQueue' = Append(dataQueue, 1)
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

SendSteerAndHostAck ==
    /\ ~steerSent
    /\ ~switched
    /\ steerSent' = TRUE
    /\ rustPendingPrompts' = IF GuardSteerClearsPending THEN 0 ELSE 1
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   branchRetryPhase, rustCompactingFlag,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

StartBranchSummaryRetry ==
    /\ branchRetryPhase = "idle"
    /\ ~switched
    /\ branchRetryPhase' = "running"
    /\ rustCompactingFlag' = TRUE
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

FinishBranchSummaryRetry ==
    /\ branchRetryPhase = "running"
    /\ branchRetryPhase' = "finished"
    /\ rustCompactingFlag' = IF GuardClearCompactingFlag THEN FALSE ELSE rustCompactingFlag
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

OpenQuestionnaire(q) ==
    /\ ~switched
    /\ qBudget < 2
    /\ q = qBudget + 1
    /\ q \notin hostPendingQ
    /\ qBudget' = qBudget + 1
    /\ hostPendingQ' = hostPendingQ \cup {q}
    /\ rustOpenQ' = IF GuardQueueQuestionnaires THEN rustOpenQ \cup {q} ELSE {q}
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, switched>>

ReplyQuestionnaire(q) ==
    /\ q \in rustOpenQ
    /\ rustOpenQ' = rustOpenQ \ {q}
    /\ hostPendingQ' = hostPendingQ \ {q}
    /\ rustOrphanedModal' = IF (rustOpenQ \ {q}) = {} THEN FALSE ELSE rustOrphanedModal
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

OpenCustomOverlay ==
    /\ ~switched
    /\ hostCustomOverlay = "idle"
    /\ hostCustomOverlay' = "open"
    /\ rustCustomOverlay' = TRUE
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, qBudget, switched>>

CloseCustomOverlayByUser ==
    /\ rustCustomOverlay
    /\ rustCustomOverlay' = FALSE
    /\ hostCustomOverlay' = IF hostCustomOverlay = "open" THEN "settled" ELSE hostCustomOverlay
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, qBudget, switched>>

HostSwitchSession ==
    /\ ~switched
    /\ switched' = TRUE
    /\ hostSession' = 2
    /\ ctrlReplaceInFlight' = TRUE
    /\ dataQueue' = IF GuardFlushDataOnReplace THEN <<>> ELSE dataQueue
    /\ hostPendingQ' = {}
    /\ rustCustomOverlay' = FALSE
    /\ IF GuardDismissAndSettleOnSwitch
       THEN /\ rustOpenQ' = {}
            /\ rustOrphanedModal' = FALSE
            /\ hostCustomOverlay' = IF hostCustomOverlay = "open" THEN "settled" ELSE hostCustomOverlay
       ELSE /\ rustOpenQ' = rustOpenQ
            /\ rustOrphanedModal' = (rustOpenQ # {})
            /\ hostCustomOverlay' = hostCustomOverlay
    /\ UNCHANGED <<creditVars, rustSession, rustAwaitingOpen, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag, qBudget>>

RustRecvSessionReplaced ==
    /\ ctrlReplaceInFlight
    /\ ctrlReplaceInFlight' = FALSE
    /\ rustSession' = 2
    /\ rustAwaitingOpen' = TRUE
    /\ rustCompactingFlag' = FALSE
    /\ rustPendingPrompts' = IF GuardSteerClearsPending THEN 0 ELSE rustPendingPrompts
    /\ UNCHANGED <<creditVars, hostSession, dataQueue, rustBleedCount,
                   steerSent, branchRetryPhase,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

RustRecvDataFrame ==
    /\ Len(dataQueue) > 0
    /\ LET frameSess == Head(dataQueue) IN
       /\ dataQueue' = Tail(dataQueue)
       /\ IF frameSess # rustSession
          THEN rustBleedCount' = IF rustBleedCount < 2 THEN rustBleedCount + 1 ELSE rustBleedCount
          ELSE UNCHANGED rustBleedCount
    /\ UNCHANGED <<creditVars, hostSession, rustSession, rustAwaitingOpen, ctrlReplaceInFlight,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

RustRecvHistoryOpen ==
    /\ rustAwaitingOpen
    /\ ~ctrlReplaceInFlight
    /\ rustAwaitingOpen' = FALSE
    /\ UNCHANGED <<creditVars, hostSession, rustSession, dataQueue, ctrlReplaceInFlight, rustBleedCount,
                   steerSent, rustPendingPrompts, branchRetryPhase, rustCompactingFlag,
                   hostPendingQ, rustOpenQ, rustOrphanedModal, hostCustomOverlay, rustCustomOverlay, qBudget, switched>>

SystemQuiescent ==
    /\ creditPhase = 3
    /\ Len(ctrlQueue) = 0
    /\ Len(wireCtrl) = 0
    /\ Len(creditWire) = 0
    /\ rustUnacked < ReplenishThreshold
    /\ ~ctrlReplaceInFlight
    /\ Len(dataQueue) = 0
    /\ ~rustAwaitingOpen
    /\ branchRetryPhase # "running"
    /\ hostPendingQ = {}
    /\ rustOpenQ = {}
    /\ hostCustomOverlay # "open"
    /\ ~rustCustomOverlay

StutterWhenQuiescent ==
    /\ SystemQuiescent
    /\ UNCHANGED vars

Next ==
    \/ EnqueueNextCreditFrame
    \/ HostPopControl
    \/ RustRecvControl
    \/ RustRecvControlBackpressure
    \/ RustFlushRetainedCredit
    \/ HostApplyCredit
    \/ HostQueueS1Data
    \/ SendSteerAndHostAck
    \/ StartBranchSummaryRetry
    \/ FinishBranchSummaryRetry
    \/ \E q \in {1, 2} : OpenQuestionnaire(q)
    \/ \E q \in {1, 2} : ReplyQuestionnaire(q)
    \/ OpenCustomOverlay
    \/ CloseCustomOverlayByUser
    \/ HostSwitchSession
    \/ RustRecvSessionReplaced
    \/ RustRecvDataFrame
    \/ RustRecvHistoryOpen
    \/ StutterWhenQuiescent

Fairness ==
    /\ WF_vars(EnqueueNextCreditFrame)
    /\ WF_vars(HostPopControl)
    /\ WF_vars(RustRecvControl)
    /\ WF_vars(RustFlushRetainedCredit)
    /\ WF_vars(HostApplyCredit)
    /\ WF_vars(FinishBranchSummaryRetry)
    /\ WF_vars(RustRecvSessionReplaced)
    /\ WF_vars(RustRecvDataFrame)
    /\ WF_vars(RustRecvHistoryOpen)
    /\ \A q \in {1, 2} : WF_vars(ReplyQuestionnaire(q))
    /\ WF_vars(CloseCustomOverlayByUser)

Spec == Init /\ [][Next]_vars /\ Fairness

NoCrossSessionDataBleed == rustBleedCount = 0
NoOrphanQuestionnairePromise == hostPendingQ \subseteq rustOpenQ
NoZombieRustModalAfterCancel == ~rustOrphanedModal
NoOrphanCustomOverlayPromise == (hostCustomOverlay = "open") => rustCustomOverlay
NoLeakedPendingPrompts == rustPendingPrompts = 0
NoStuckCompactingFlag == (branchRetryPhase = "finished") => ~rustCompactingFlag

Safety ==
    /\ TypeOK
    /\ NoCrossSessionDataBleed
    /\ NoOrphanQuestionnairePromise
    /\ NoZombieRustModalAfterCancel
    /\ NoOrphanCustomOverlayPromise
    /\ NoLeakedPendingPrompts
    /\ NoStuckCompactingFlag

CreditEventuallyDrains ==
    <>(creditPhase = 3 /\ Len(ctrlQueue) = 0 /\ Len(wireCtrl) = 0)

SessionAndModalsEventuallySettle ==
    <>(~ctrlReplaceInFlight /\ Len(dataQueue) = 0 /\ ~rustAwaitingOpen /\ hostPendingQ = {} /\ rustOpenQ = {} /\ hostCustomOverlay # "open")

Liveness ==
    /\ CreditEventuallyDrains
    /\ SessionAndModalsEventuallySettle
====
