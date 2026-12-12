---------------- MODULE ExecSessionLifecycle ----------------
\* Boundary 2: Exec PTY tool session manager + bridge session archive lifecycle.
\* Source mapping:
\*   - src/execution/exec/session-manager.ts
\*     (finishResult L227-277, deleteSession L279-285, exposeSession, shutdown L521-544)
\*   - src/execution/exec/bridge-session.ts
\*     (fail L164-169, finalizeArchive L275-280)
\*   - src/execution/exec/output-buffer.ts
\*     (slice L135-158, dispose)
EXTENDS Naturals, FiniteSets

CONSTANTS
    RecheckExitAfterPreserve,  \* TRUE: if process exited during preserveNativeArchive, finish/delete instead of leaking
    SerializeFinishResult,     \* TRUE: per-session mutex around finishResult
    ShareFinalizePromise,      \* TRUE: finalizeArchive shares in-flight promise instead of returning stale cache
    GuardPostShutdownReplay,   \* TRUE: do not write completedResults after shutdown()
    GuardFailAfterExit         \* TRUE: bridge-session fail() does not overwrite committed exitCode

Callers == {"c1", "c2"}

VARIABLES
    \* Process / bridge state
    procState,         \* "running" | "exited_ok" | "exited_err"
    archiveState,      \* "none" | "preserving" | "finalizing" | "finalized"
    archiveFlagSet,    \* bridge-session archiveFinalized boolean

    \* SessionManager state
    inSessions,        \* session present in sessions Map
    exposed,           \* session.exposed
    bufferDisposed,    \* session.buffer.disposed
    unreadOutput,      \* TRUE = unconsumed output exists in buffer
    completedReplay,   \* "none" | "full" | "empty_corrupt"
    shuttingDown,      \* manager shuttingDown flag

    \* Per-caller state machines
    pc,                \* Caller -> program counter
    snapCompleted,     \* Caller -> local `completed` snapshot at finishResult:232
    gotStaleArchive,   \* TRUE if a caller received pre-finalization archive receipt
    readDisposedBuf,   \* TRUE if a caller sliced a disposed buffer
    returnedDeadSid,   \* TRUE if a caller returned session_id for an already-exited unexposed session
    exitOverwritten,   \* TRUE if exitCode=0 was overwritten to 1 by late fail()
    lockHolder         \* "none" | "c1" | "c2" (used when SerializeFinishResult=TRUE)

vars == <<procState, archiveState, archiveFlagSet, inSessions, exposed, bufferDisposed,
          unreadOutput, completedReplay, shuttingDown, pc, snapCompleted,
          gotStaleArchive, readDisposedBuf, returnedDeadSid, exitOverwritten, lockHolder>>

PCs == {"idle", "preserving", "finalizing", "force_terminating", "force_finalizing", "done"}

TypeOK ==
    /\ procState \in {"running", "exited_ok", "exited_err"}
    /\ archiveState \in {"none", "preserving", "finalizing", "finalized"}
    /\ archiveFlagSet \in BOOLEAN
    /\ inSessions \in BOOLEAN /\ exposed \in BOOLEAN /\ bufferDisposed \in BOOLEAN
    /\ unreadOutput \in BOOLEAN
    /\ completedReplay \in {"none", "full", "empty_corrupt"}
    /\ shuttingDown \in BOOLEAN
    /\ pc \in [Callers -> PCs]
    /\ snapCompleted \in [Callers -> BOOLEAN]
    /\ gotStaleArchive \in BOOLEAN /\ readDisposedBuf \in BOOLEAN
    /\ returnedDeadSid \in BOOLEAN /\ exitOverwritten \in BOOLEAN
    /\ lockHolder \in {"none"} \cup Callers

Init ==
    /\ procState = "running" /\ archiveState = "none" /\ archiveFlagSet = FALSE
    /\ inSessions = TRUE /\ exposed = FALSE /\ bufferDisposed = FALSE
    /\ unreadOutput = TRUE /\ completedReplay = "none" /\ shuttingDown = FALSE
    /\ pc = [c \in Callers |-> "idle"]
    /\ snapCompleted = [c \in Callers |-> FALSE]
    /\ gotStaleArchive = FALSE /\ readDisposedBuf = FALSE
    /\ returnedDeadSid = FALSE /\ exitOverwritten = FALSE
    /\ lockHolder = "none"

\* Process exits cleanly with exitCode = 0
ProcessExitOk ==
    /\ procState = "running" /\ ~shuttingDown
    /\ procState' = "exited_ok"
    /\ UNCHANGED <<archiveState, archiveFlagSet, inSessions, exposed, bufferDisposed,
                   unreadOutput, completedReplay, shuttingDown, pc, snapCompleted,
                   gotStaleArchive, readDisposedBuf, returnedDeadSid, exitOverwritten, lockHolder>>

\* Caller kill() terminates a running process before entering finishResult
CallerKill ==
    /\ procState = "running" /\ inSessions /\ ~shuttingDown
    /\ procState' = "exited_err"
    /\ UNCHANGED <<archiveState, archiveFlagSet, inSessions, exposed, bufferDisposed,
                   unreadOutput, completedReplay, shuttingDown, pc, snapCompleted,
                   gotStaleArchive, readDisposedBuf, returnedDeadSid, exitOverwritten, lockHolder>>

\* Caller kill() forced-cleanup enters serialized finishQueue when process ignores termination past grace
EnterForcedKill(c) ==
    /\ pc[c] = "idle" /\ procState = "running" /\ inSessions /\ ~shuttingDown
    /\ (SerializeFinishResult => lockHolder = "none")
    /\ lockHolder' = IF SerializeFinishResult THEN c ELSE lockHolder
    /\ pc' = [pc EXCEPT ![c] = "force_terminating"]
    /\ unreadOutput' = FALSE
    /\ UNCHANGED <<procState, archiveState, archiveFlagSet, inSessions, exposed, bufferDisposed,
                   completedReplay, shuttingDown, snapCompleted, gotStaleArchive, readDisposedBuf,
                   returnedDeadSid, exitOverwritten>>

\* Forced-kill resumes after await terminate(); slices tail buffer then awaits finalizeArchive
AfterForcedTerminate(c) ==
    /\ pc[c] = "force_terminating"
    /\ IF GuardPostShutdownReplay /\ (shuttingDown \/ ~inSessions) THEN
          /\ pc' = [pc EXCEPT ![c] = "done"]
          /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
          /\ UNCHANGED <<procState, archiveState, archiveFlagSet, readDisposedBuf>>
       ELSE
          /\ readDisposedBuf' = (readDisposedBuf \/ bufferDisposed)
          /\ procState' = "exited_err"
          /\ archiveFlagSet' = TRUE
          /\ archiveState' = IF archiveState = "finalized" THEN "finalized" ELSE "finalizing"
          /\ pc' = [pc EXCEPT ![c] = "force_finalizing"]
          /\ UNCHANGED lockHolder
    /\ UNCHANGED <<inSessions, exposed, bufferDisposed, unreadOutput, completedReplay, shuttingDown,
                   snapCompleted, gotStaleArchive, returnedDeadSid, exitOverwritten>>

\* Forced-kill resumes after await finalizeArchive; ManagerShutdown may interleave before this step
CompleteForcedKill(c) ==
    /\ pc[c] = "force_finalizing"
    /\ (ShareFinalizePromise => archiveState = "finalized")
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
    /\ IF GuardPostShutdownReplay /\ shuttingDown THEN
          UNCHANGED <<inSessions, bufferDisposed, completedReplay>>
       ELSE
          /\ inSessions' = FALSE
          /\ bufferDisposed' = TRUE
          /\ completedReplay' = IF completedReplay = "none" THEN "full" ELSE "empty_corrupt"
    /\ UNCHANGED <<procState, archiveState, archiveFlagSet, exposed, unreadOutput, shuttingDown,
                   snapCompleted, gotStaleArchive, readDisposedBuf, returnedDeadSid, exitOverwritten>>

\* Late poll/startup error invokes bridge-session fail(error) (L164-169).
\* NOTE: Code-level repro proved `pollQueue` serialization + L101 (`if (exitCode !== undefined) return`)
\* prevents fail() from running after exitCode is committed in current HEAD!
\* We keep GuardFailAfterExit=TRUE in current-head too (reflecting the real L101/pollQueue guard),
\* while retaining ctrl-late-fail-overwrite-exit to show what breaks if L101/pollQueue were weakened.
LateBridgeFail ==
    /\ procState = "exited_ok" /\ inSessions
    /\ IF GuardFailAfterExit
       THEN UNCHANGED <<procState, exitOverwritten>>
       ELSE /\ procState' = "exited_err" /\ exitOverwritten' = TRUE
    /\ UNCHANGED <<archiveState, archiveFlagSet, inSessions, exposed, bufferDisposed,
                   unreadOutput, completedReplay, shuttingDown, pc, snapCompleted,
                   gotStaleArchive, readDisposedBuf, returnedDeadSid, lockHolder>>

\* Caller enters finishResult (session-manager.ts:293-350), including queued callers waking after ManagerShutdown
EnterFinish(c) ==
    /\ pc[c] = "idle"
    /\ (inSessions \/ shuttingDown)
    /\ (SerializeFinishResult => lockHolder = "none")
    /\ IF GuardPostShutdownReplay /\ (shuttingDown \/ ~inSessions) THEN
          \* Guarded: throws immediately without reading disposed buffer or returning dead session_id
          /\ pc' = [pc EXCEPT ![c] = "done"]
          /\ UNCHANGED <<archiveState, archiveFlagSet, unreadOutput, snapCompleted,
                         gotStaleArchive, readDisposedBuf, lockHolder>>
       ELSE
          /\ lockHolder' = IF SerializeFinishResult THEN c ELSE lockHolder
          /\ LET isDone == (procState # "running")
             IN /\ snapCompleted' = [snapCompleted EXCEPT ![c] = isDone]
                /\ readDisposedBuf' = (readDisposedBuf \/ bufferDisposed)
                /\ IF ~isDone THEN
                      \* Running + truncated -> awaits preserveNativeArchive (L331)
                      /\ pc' = [pc EXCEPT ![c] = "preserving"]
                      /\ archiveState' = IF archiveState = "none" THEN "preserving" ELSE archiveState
                      /\ UNCHANGED <<archiveFlagSet, unreadOutput, gotStaleArchive>>
                   ELSE
                      \* Exited -> consumes buffer (emittedOffset = endOffset) then awaits finalizeArchive (L277)
                      /\ unreadOutput' = FALSE
                      /\ IF archiveFlagSet THEN
                            \* Second concurrent finalizeArchive call! (bridge-session.ts:277)
                            /\ gotStaleArchive' = (gotStaleArchive \/ (~ShareFinalizePromise /\ archiveState # "finalized"))
                            /\ pc' = [pc EXCEPT ![c] = "finalizing"]
                            /\ UNCHANGED <<archiveState, archiveFlagSet>>
                         ELSE
                            /\ archiveFlagSet' = TRUE
                            /\ archiveState' = "finalizing"
                            /\ pc' = [pc EXCEPT ![c] = "finalizing"]
                            /\ UNCHANGED gotStaleArchive
    /\ UNCHANGED <<procState, inSessions, exposed, bufferDisposed, completedReplay,
                   shuttingDown, returnedDeadSid, exitOverwritten>>

\* Caller resumes after await preserveNativeArchive (L331-346)
CompletePreserve(c) ==
    /\ pc[c] = "preserving"
    /\ IF GuardPostShutdownReplay /\ (shuttingDown \/ ~inSessions) THEN
          /\ pc' = [pc EXCEPT ![c] = "done"]
          /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
          /\ UNCHANGED <<exposed, unreadOutput, archiveFlagSet, archiveState, returnedDeadSid, readDisposedBuf>>
       ELSE IF procState # "running" THEN
          IF RecheckExitAfterPreserve THEN
             \* Fixed: slice tail buffer and transition to finalization/cleanup instead of exposing dead session
             /\ readDisposedBuf' = (readDisposedBuf \/ bufferDisposed)
             /\ pc' = [pc EXCEPT ![c] = "finalizing"]
             /\ unreadOutput' = FALSE
             /\ archiveFlagSet' = TRUE
             /\ archiveState' = IF archiveState = "finalized" THEN "finalized" ELSE "finalizing"
             /\ UNCHANGED <<exposed, returnedDeadSid, lockHolder>>
          ELSE
             \* Unchecked: exposeSession(session) bails out (exitCode != undefined),
             \* deleteSession NEVER runs, returns dead session_id & leaks session!
             /\ pc' = [pc EXCEPT ![c] = "done"]
             /\ returnedDeadSid' = (returnedDeadSid \/ (~exposed /\ inSessions))
             /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
             /\ UNCHANGED <<exposed, unreadOutput, archiveFlagSet, archiveState, readDisposedBuf>>
       ELSE IF shuttingDown THEN
          \* Unchecked post-shutdown: returned live session_id for a destroyed session
          /\ pc' = [pc EXCEPT ![c] = "done"]
          /\ returnedDeadSid' = TRUE
          /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
          /\ UNCHANGED <<exposed, unreadOutput, archiveFlagSet, archiveState, readDisposedBuf>>
       ELSE
          /\ exposed' = TRUE
          /\ pc' = [pc EXCEPT ![c] = "done"]
          /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
          /\ UNCHANGED <<unreadOutput, archiveFlagSet, archiveState, returnedDeadSid, readDisposedBuf>>
    /\ UNCHANGED <<procState, inSessions, bufferDisposed, completedReplay, shuttingDown,
                   snapCompleted, gotStaleArchive, exitOverwritten>>

\* Bridge finishes finalizeArchive RPC
BridgeCompleteFinalize ==
    /\ archiveState = "finalizing"
    /\ archiveState' = "finalized"
    /\ UNCHANGED <<procState, archiveFlagSet, inSessions, exposed, bufferDisposed,
                   unreadOutput, completedReplay, shuttingDown, pc, snapCompleted,
                   gotStaleArchive, readDisposedBuf, returnedDeadSid, exitOverwritten, lockHolder>>

\* Caller resumes after await finalizeArchive -> deleteSession + rememberCompletedResult (L271-276)
CompleteFinalize(c) ==
    /\ pc[c] = "finalizing"
    /\ (ShareFinalizePromise => archiveState = "finalized")
    \* In current HEAD, a 2nd caller hitting `if (archiveFinalized) return cachedArchive`
    \* returns immediately even while archiveState = "finalizing"!
    /\ (archiveState = "finalized" \/ (~ShareFinalizePromise /\ \E other \in Callers \ {c} : pc[other] = "finalizing"))
    /\ inSessions' = FALSE
    /\ bufferDisposed' = TRUE
    /\ pc' = [pc EXCEPT ![c] = "done"]
    /\ lockHolder' = IF lockHolder = c THEN "none" ELSE lockHolder
    /\ IF GuardPostShutdownReplay /\ shuttingDown THEN
          UNCHANGED completedReplay
       ELSE
          \* If another caller already consumed output before this caller entered, this snapshot is empty!
          completedReplay' =
              IF completedReplay = "none" /\ ~(\E other \in Callers \ {c} : pc[other] = "done" /\ snapCompleted[other])
              THEN IF ~unreadOutput /\ \E other \in Callers \ {c} : pc[other] = "finalizing" /\ snapCompleted[other]
                   THEN "empty_corrupt"
                   ELSE "full"
              ELSE "empty_corrupt"
    /\ UNCHANGED <<procState, archiveState, archiveFlagSet, exposed, unreadOutput, shuttingDown,
                   snapCompleted, gotStaleArchive, readDisposedBuf, returnedDeadSid, exitOverwritten>>

\* Manager shutdown() (L521-544): clears sessions & completedResults, disposes buffers
ManagerShutdown ==
    /\ ~shuttingDown
    /\ shuttingDown' = TRUE
    /\ inSessions' = FALSE
    /\ bufferDisposed' = TRUE
    /\ completedReplay' = "none"
    /\ UNCHANGED <<procState, archiveState, archiveFlagSet, exposed, unreadOutput, pc,
                   snapCompleted, gotStaleArchive, readDisposedBuf, returnedDeadSid,
                   exitOverwritten, lockHolder>>

\* Terminal stutter once session is gone or no further work possible
TerminalDone ==
    /\ \A c \in Callers : pc[c] \in {"idle", "done"}
    /\ (shuttingDown \/ (~inSessions /\ procState # "running") \/
        (procState # "running" /\ \E c \in Callers : pc[c] = "done"))
    /\ UNCHANGED vars

Next ==
    \/ ProcessExitOk
    \/ CallerKill
    \/ \E c \in Callers : EnterForcedKill(c)
    \/ \E c \in Callers : AfterForcedTerminate(c)
    \/ \E c \in Callers : CompleteForcedKill(c)
    \/ LateBridgeFail
    \/ \E c \in Callers : EnterFinish(c)
    \/ \E c \in Callers : CompletePreserve(c)
    \/ BridgeCompleteFinalize
    \/ \E c \in Callers : CompleteFinalize(c)
    \/ ManagerShutdown
    \/ TerminalDone

Fairness ==
    /\ WF_vars(ProcessExitOk)
    /\ WF_vars(BridgeCompleteFinalize)
    /\ \A c \in Callers : WF_vars(CompletePreserve(c))
    /\ \A c \in Callers : WF_vars(CompleteFinalize(c))
    /\ \A c \in Callers : WF_vars(AfterForcedTerminate(c))
    /\ \A c \in Callers : WF_vars(CompleteForcedKill(c))

Spec == Init /\ [][Next]_vars /\ Fairness

\* --- Safety Invariants ---
NoStaleArchiveReceipt == ~gotStaleArchive
NoEmptyCorruptReplay == completedReplay # "empty_corrupt"
NoPostShutdownReplay == shuttingDown => completedReplay = "none"
NoDisposedBufferRead == ~readDisposedBuf
NoReturnedDeadSid == ~returnedDeadSid
NoExitCodeOverwrite == ~exitOverwritten

\* --- Temporal Liveness ---
\* Once process exits without being exposed and a caller finishes, the session MUST not remain leaked in `sessions`!
ExitedSessionEventuallyCleaned ==
    (procState # "running" /\ ~exposed /\ \E c \in Callers : pc[c] = "done") ~> ~inSessions
====
