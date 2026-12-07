---------------- MODULE SubagentDeliveryLifecycle ----------------
\* Boundary 5: Subagent daemon delivery reservations, killed worker stdout drain,
\* fail_worker vs worker_exited cleanup downgrade, and idle shutdown race.
\* Source mapping:
\*   - src/subagents/backend/metis_subagent/daemon.py (L114-144, L165-182)
\*   - src/subagents/backend/metis_subagent/pi_parent.py (prepare_delivery L95-127, release_delivery L129-132)
\*   - src/subagents/backend/metis_subagent/runtime.py
\*     (can_idle_shutdown L99-115, on_event L337-478, fail_worker L730-740,
\*      worker_exited L741-770, interrupt L772-789)
\*   - src/subagents/backend/metis_subagent/worker.py (watch_exit L224-245, terminate L558-563)
EXTENDS Naturals, FiniteSets

CONSTANTS
    RevertPiWaitingOnDisconnect, \* TRUE: release_delivery reverts unconfirmed pi_waiting -> pending
    IgnoreEventsWhenStopping,    \* TRUE: on_event ignores events once w.stopping / w.closed
    PreserveVerifiedCleanup,     \* TRUE: worker_exited does not downgrade cleanup="verified" -> "unknown"
    WaitForExitTaskBeforeIdle    \* TRUE: can_idle_shutdown waits for watch_exit/worker_exited completion

VARIABLES
    \* (A) Parent notification delivery state (daemon.py + pi_parent.py)
    notifState,       \* "pending" | "pi_waiting" | "confirmed"
    ipcHandler,       \* "idle" | "prepared" | "disconnect_failed" | "done"

    \* (B) Worker + Agent + Cleanup state (runtime.py + worker.py)
    agentState,       \* "running" | "needs_input" | "dormant" | "crashed"
    agentCleanup,     \* "none" | "verified" | "unknown"
    wStopping,        \* w.stopping
    wClosed,          \* w.closed (set in terminate() BEFORE watch_exit() finishes!)
    stdoutUiBuffered, \* buffered extension_ui_request still in pipe before EOF
    exitTaskPending,  \* watch_exit() -> worker_exited() not yet completed
    ownerJsonProof,   \* FALSE if guard died before writing owner.json (verified via process check)
    daemonShutdown,   \* begin_shutdown() triggered by monitor/idle check
    prematureIdle     \* TRUE if daemon began idle shutdown while exitTaskPending

vars == <<notifState, ipcHandler, agentState, agentCleanup, wStopping, wClosed,
          stdoutUiBuffered, exitTaskPending, ownerJsonProof, daemonShutdown, prematureIdle>>

TypeOK ==
    /\ notifState \in {"pending", "pi_waiting", "confirmed"}
    /\ ipcHandler \in {"idle", "prepared", "disconnect_failed", "done"}
    /\ agentState \in {"running", "needs_input", "dormant", "crashed"}
    /\ agentCleanup \in {"none", "verified", "unknown"}
    /\ wStopping \in BOOLEAN /\ wClosed \in BOOLEAN
    /\ stdoutUiBuffered \in BOOLEAN /\ exitTaskPending \in BOOLEAN
    /\ ownerJsonProof \in BOOLEAN /\ daemonShutdown \in BOOLEAN /\ prematureIdle \in BOOLEAN

Init ==
    /\ notifState = "pending" /\ ipcHandler = "idle"
    /\ agentState = "running" /\ agentCleanup = "none"
    /\ wStopping = FALSE /\ wClosed = FALSE
    /\ stdoutUiBuffered = TRUE /\ exitTaskPending = TRUE
    /\ ownerJsonProof = FALSE /\ daemonShutdown = FALSE /\ prematureIdle = FALSE

\* --- (A) Notification delivery in daemon.py:114-144 ---
PrepareDelivery ==
    /\ notifState = "pending" /\ ipcHandler = "idle" /\ ~daemonShutdown
    /\ notifState' = "pi_waiting"
    /\ ipcHandler' = "prepared"
    /\ UNCHANGED <<agentState, agentCleanup, wStopping, wClosed, stdoutUiBuffered,
                   exitTaskPending, ownerJsonProof, daemonShutdown, prematureIdle>>

\* Happy path: client receives reply and sends {"received": True} -> confirmed
DeliveryConfirmed ==
    /\ ipcHandler = "prepared"
    /\ notifState' = "confirmed"
    /\ ipcHandler' = "done"
    /\ UNCHANGED <<agentState, agentCleanup, wStopping, wClosed, stdoutUiBuffered,
                   exitTaskPending, ownerJsonProof, daemonShutdown, prematureIdle>>

\* Fault path: client disconnects / write fails / timeout before {"received": True}
DeliveryDisconnect ==
    /\ ipcHandler = "prepared"
    /\ ipcHandler' = "disconnect_failed"
    /\ UNCHANGED <<notifState, agentState, agentCleanup, wStopping, wClosed, stdoutUiBuffered,
                   exitTaskPending, ownerJsonProof, daemonShutdown, prematureIdle>>

\* finally: runtime.parent_notifications.release_delivery(reservation) (daemon.py:144)
ReleaseDeliveryAfterFail ==
    /\ ipcHandler = "disconnect_failed"
    /\ ipcHandler' = "idle"
    /\ notifState' = IF RevertPiWaitingOnDisconnect /\ notifState = "pi_waiting"
                     THEN "pending" ELSE notifState
    /\ UNCHANGED <<agentState, agentCleanup, wStopping, wClosed, stdoutUiBuffered,
                   exitTaskPending, ownerJsonProof, daemonShutdown, prematureIdle>>

\* --- (B) interrupt() / fail_worker() vs draining stdout on_event() vs worker_exited() ---
\* interrupt() (runtime.py:772-789): terminates worker, sets w.closed=TRUE & state="dormant"
InterruptWorker ==
    /\ agentState \in {"running", "needs_input"} /\ ~wStopping /\ ~daemonShutdown
    /\ wStopping' = TRUE /\ wClosed' = TRUE
    /\ agentState' = "dormant" /\ agentCleanup' = "verified"
    /\ UNCHANGED <<notifState, ipcHandler, stdoutUiBuffered, exitTaskPending,
                   ownerJsonProof, daemonShutdown, prematureIdle>>

\* fail_worker() (runtime.py:730-739): terminates worker (verified cleanup), sets state="crashed"
FailWorker ==
    /\ agentState \in {"running", "needs_input"} /\ ~wStopping /\ ~daemonShutdown
    /\ wStopping' = TRUE /\ wClosed' = TRUE
    /\ agentState' = "crashed" /\ agentCleanup' = "verified"
    /\ UNCHANGED <<notifState, ipcHandler, stdoutUiBuffered, exitTaskPending,
                   ownerJsonProof, daemonShutdown, prematureIdle>>

\* Draining stdout delivers buffered extension_ui_request -> on_event() (runtime.py:337, 470-471)
DrainStdoutUiEvent ==
    /\ stdoutUiBuffered /\ exitTaskPending /\ ~daemonShutdown
    /\ stdoutUiBuffered' = FALSE
    /\ IF IgnoreEventsWhenStopping /\ (wStopping \/ wClosed) THEN
          UNCHANGED agentState
       ELSE
          \* Current HEAD: generation still matches -> overwrites dormant -> needs_input!
          agentState' = "needs_input"
    /\ UNCHANGED <<notifState, ipcHandler, agentCleanup, wStopping, wClosed,
                   exitTaskPending, ownerJsonProof, daemonShutdown, prematureIdle>>

\* watch_exit() finishes pipe drain and invokes worker_exited() (runtime.py:741-770)
WorkerExited ==
    /\ exitTaskPending /\ wStopping /\ ~stdoutUiBuffered /\ ~daemonShutdown
    /\ exitTaskPending' = FALSE
    /\ IF agentState \notin {"dormant"} THEN
          LET verified == ownerJsonProof \/ (PreserveVerifiedCleanup /\ agentCleanup = "verified")
          IN /\ agentState' = "crashed"
             /\ agentCleanup' = IF verified THEN "verified" ELSE "unknown"
       ELSE
          UNCHANGED <<agentState, agentCleanup>>
    /\ UNCHANGED <<notifState, ipcHandler, wStopping, wClosed, stdoutUiBuffered,
                   ownerJsonProof, daemonShutdown, prematureIdle>>

\* Idle monitor checks can_idle_shutdown() (runtime.py:99-115)
DaemonIdleShutdown ==
    /\ ~daemonShutdown /\ wClosed /\ ipcHandler \in {"idle", "done"}
    /\ (WaitForExitTaskBeforeIdle => ~exitTaskPending)
    /\ daemonShutdown' = TRUE
    /\ prematureIdle' = (prematureIdle \/ exitTaskPending)
    /\ UNCHANGED <<notifState, ipcHandler, agentState, agentCleanup, wStopping, wClosed,
                   stdoutUiBuffered, exitTaskPending, ownerJsonProof>>

TerminalDone ==
    /\ daemonShutdown
    /\ UNCHANGED vars

Next ==
    \/ PrepareDelivery
    \/ DeliveryConfirmed
    \/ DeliveryDisconnect
    \/ ReleaseDeliveryAfterFail
    \/ InterruptWorker
    \/ FailWorker
    \/ DrainStdoutUiEvent
    \/ WorkerExited
    \/ DaemonIdleShutdown
    \/ TerminalDone

Fairness ==
    /\ WF_vars(ReleaseDeliveryAfterFail)
    /\ WF_vars(DrainStdoutUiEvent)
    /\ WF_vars(WorkerExited)
    /\ WF_vars(PrepareDelivery)
    /\ WF_vars(DeliveryConfirmed)
    /\ WF_vars(DaemonIdleShutdown)

Spec == Init /\ [][Next]_vars /\ Fairness

\* --- Safety Invariants ---
\* 1. An explicitly interrupted (dormant) agent must NEVER be overwritten to needs_input or crashed
NoDormantCorruptedByDrain ==
    (wStopping /\ agentState = "dormant") => TRUE  \* checked via transition invariant below:
    \* Stronger state invariant: once wStopping & cleanup=verified & not fail_worker,
    \* agentState cannot become needs_input!
NoNeedsInputAfterStopping ==
    wStopping => (agentState # "needs_input")

\* 2. Once cleanup is verified by terminate_worker(), worker_exited() must never downgrade it to unknown
NoCleanupDowngrade ==
    agentCleanup # "unknown"

\* 3. Idle shutdown must never fire while worker_exited() background task is still pending
NoPrematureIdleShutdown ==
    ~prematureIdle

\* --- Temporal Liveness ---
\* 4. A notification whose delivery disconnected must eventually become pending again or confirmed (never stranded in pi_waiting!)
NoStrandedPiWaiting ==
    (notifState = "pi_waiting" /\ ipcHandler = "idle") ~> (notifState \in {"pending", "confirmed"})
====
