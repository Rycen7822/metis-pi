---------------- MODULE CodemodeAndNested ----------------
\* Boundary 3:
\*   (A) Codemode model concurrency limiter (`createLimiter` in execute.js:244-259)
\*   (B) Execution.finish() sync abort vs finally { tracker.close() } window
\*       (0006-codemode-limits-stability-and-summary.patch)
\*   (C) Nested tool capture lifecycle (src/condense/nested-capture.ts:9-69)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Limit,                         \* Concurrency cap (e.g. 1 for minimal state space, models limit=4)
    LoopAndTransferSlot,           \* TRUE: while-loop + direct slot handoff in createLimiter
    ClassifyAbortedAsCancelled,    \* TRUE: tracker classifies aborted calls as cancelled, guards post-close
    GuardNestedLateAndDup          \* TRUE: nested-capture rejects duplicate active IDs & post-parent-end starts

Callers == {"t1", "t2", "t3"}
ChildIds == {"ch1", "ch2"}

VARIABLES
    \* (A) createLimiter state
    limActive,       \* 0..3
    limWaitQ,        \* sequence of Callers waiting in `waiting`
    limPC,           \* Caller -> "init" | "waiting" | "woken" | "running" | "done"

    \* (B) Execution.finish() <-> CodemodeCallTracker window
    execFinished,    \* Execution.finished (sync abort sent to callSignal)
    trackerClosed,   \* finally { tracker.close() } has run
    callAborted,     \* callSignal.aborted
    toolSettledAs,   \* "none" | "ok" | "error" | "cancelled"
    lateImgAdded,    \* TRUE if addGeneratedImages() mutated state after tracker.close()

    \* (C) nested-capture.ts state (1 parent root, 2 logical nested calls sharing or distinct IDs)
    parentEnded,     \* tool_result fired for parent
    rootExists,      \* roots.has(root)
    rootEnded,       \* state.ended
    rootPending,     \* state.pending (0..2)
    activeIds,       \* subset of ChildIds currently in `calls` Map
    child1State,     \* "init" | "started" | "ended"
    child2State,     \* "init" | "started" | "ended"
    child2Id,        \* "ch1" (duplicate ID!) or "ch2" (distinct ID)
    lateArchiveWrite \* TRUE if nested child started AFTER parent tool_result deleted root

vars == <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
          toolSettledAs, lateImgAdded, parentEnded, rootExists, rootEnded,
          rootPending, activeIds, child1State, child2State, child2Id, lateArchiveWrite>>

TypeOK ==
    /\ limActive \in 0..3
    /\ limWaitQ \in Seq(Callers) /\ Len(limWaitQ) <= 3
    /\ limPC \in [Callers -> {"init", "waiting", "woken", "running", "done"}]
    /\ execFinished \in BOOLEAN /\ trackerClosed \in BOOLEAN /\ callAborted \in BOOLEAN
    /\ toolSettledAs \in {"none", "ok", "error", "cancelled"}
    /\ lateImgAdded \in BOOLEAN
    /\ parentEnded \in BOOLEAN /\ rootExists \in BOOLEAN /\ rootEnded \in BOOLEAN
    /\ rootPending \in 0..2 /\ activeIds \subseteq ChildIds
    /\ child1State \in {"init", "started", "ended"}
    /\ child2State \in {"init", "started", "ended"}
    /\ child2Id \in ChildIds
    /\ lateArchiveWrite \in BOOLEAN

Init ==
    /\ limActive = 0 /\ limWaitQ = <<>> /\ limPC = [c \in Callers |-> "init"]
    /\ execFinished = FALSE /\ trackerClosed = FALSE /\ callAborted = FALSE
    /\ toolSettledAs = "none" /\ lateImgAdded = FALSE
    /\ parentEnded = FALSE /\ rootExists = FALSE /\ rootEnded = FALSE
    /\ rootPending = 0 /\ activeIds = {}
    /\ child1State = "init" /\ child2State = "init" /\ child2Id = "ch2"
    /\ lateArchiveWrite = FALSE

\* --- (A) createLimiter (execute.js:244-259) ---
\* Synchronous entry into limit(run)
LimEnter(c) ==
    /\ limPC[c] = "init"
    /\ IF limActive >= Limit THEN
          /\ limWaitQ' = Append(limWaitQ, c)
          /\ limPC' = [limPC EXCEPT ![c] = "waiting"]
          /\ UNCHANGED limActive
       ELSE
          /\ limActive' = limActive + 1
          /\ limPC' = [limPC EXCEPT ![c] = "running"]
          /\ UNCHANGED limWaitQ
    /\ UNCHANGED <<execFinished, trackerClosed, callAborted, toolSettledAs, lateImgAdded,
                   parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* Running caller finishes `finally { active--; waiting.shift()?.(); }`
LimFinish(c) ==
    /\ limPC[c] = "running"
    /\ limPC' = IF Len(limWaitQ) > 0
                THEN [limPC EXCEPT ![c] = "done", ![Head(limWaitQ)] = "woken"]
                ELSE [limPC EXCEPT ![c] = "done"]
    /\ limWaitQ' = IF Len(limWaitQ) > 0 THEN Tail(limWaitQ) ELSE limWaitQ
    /\ limActive' = IF LoopAndTransferSlot /\ Len(limWaitQ) > 0
                    THEN limActive      \* Direct slot handoff: active stays unchanged!
                    ELSE limActive - 1  \* Current HEAD: decrements BEFORE woken microtask runs!
    /\ UNCHANGED <<execFinished, trackerClosed, callAborted, toolSettledAs, lateImgAdded,
                   parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* Woken waiter resumes its microtask after `await new Promise(...)`
LimResumeWoken(c) ==
    /\ limPC[c] = "woken"
    /\ IF LoopAndTransferSlot THEN
          \* Fixed: slot was already transferred (or re-checked in while loop)
          /\ limPC' = [limPC EXCEPT ![c] = "running"]
          /\ UNCHANGED limActive
       ELSE
          \* Current HEAD: unconditionally executes `active++` after `if (active >= limit) await`!
          /\ limActive' = limActive + 1
          /\ limPC' = [limPC EXCEPT ![c] = "running"]
    /\ UNCHANGED <<limWaitQ, execFinished, trackerClosed, callAborted, toolSettledAs, lateImgAdded,
                   parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* --- (B) Execution.finish() abort vs tracker.close() ---
ExecFinishSync ==
    /\ ~execFinished
    /\ execFinished' = TRUE
    /\ callAborted' = TRUE
    /\ UNCHANGED <<limActive, limWaitQ, limPC, trackerClosed, toolSettledAs, lateImgAdded,
                   parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* Cooperative tool rejects due to callSignal abort BEFORE channel.stop() resolves
ToolSettleOnAbort ==
    /\ callAborted /\ toolSettledAs = "none"
    /\ IF trackerClosed THEN
          UNCHANGED toolSettledAs
       ELSE
          toolSettledAs' = IF ClassifyAbortedAsCancelled THEN "cancelled" ELSE "error"
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   lateImgAdded, parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* channel.stop() resolves -> executeCodemode finally { tracker.close() }
TrackerCloseFinally ==
    /\ execFinished /\ ~trackerClosed
    /\ trackerClosed' = TRUE
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, callAborted, toolSettledAs,
                   lateImgAdded, parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* Unawaited models.generateImages() resolves after tracker.close() (execute.js:805)
LateGenerateImage ==
    /\ trackerClosed /\ ~lateImgAdded
    /\ IF ClassifyAbortedAsCancelled THEN UNCHANGED lateImgAdded ELSE lateImgAdded' = TRUE
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   toolSettledAs, parentEnded, rootExists, rootEnded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

\* --- (C) nested-capture.ts ---
Child1Start ==
    /\ child1State = "init"
    /\ IF GuardNestedLateAndDup /\ (parentEnded \/ "ch1" \in activeIds) THEN
          /\ child1State' = "ended"
          /\ UNCHANGED <<rootExists, rootEnded, rootPending, activeIds, lateArchiveWrite>>
       ELSE
          /\ child1State' = "started"
          /\ rootExists' = TRUE
          /\ rootEnded' = IF rootExists THEN rootEnded ELSE FALSE
          /\ rootPending' = rootPending + 1
          /\ activeIds' = activeIds \cup {"ch1"}
          /\ lateArchiveWrite' = (lateArchiveWrite \/ parentEnded)
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   toolSettledAs, lateImgAdded, parentEnded, child2State, child2Id>>

\* Child 2 can start with distinct ID "ch2" OR duplicate ID "ch1" (reused/colliding toolCallId)
Child2Start(id) ==
    /\ child2State = "init" /\ id \in ChildIds
    /\ IF GuardNestedLateAndDup /\ (parentEnded \/ id \in activeIds) THEN
          /\ child2State' = "ended" /\ child2Id' = id
          /\ UNCHANGED <<rootExists, rootEnded, rootPending, activeIds, lateArchiveWrite>>
       ELSE
          /\ child2State' = "started" /\ child2Id' = id
          /\ rootExists' = TRUE
          /\ rootEnded' = IF rootExists THEN rootEnded ELSE FALSE
          /\ rootPending' = rootPending + 1
          /\ activeIds' = activeIds \cup {id}
          /\ lateArchiveWrite' = (lateArchiveWrite \/ parentEnded)
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   toolSettledAs, lateImgAdded, parentEnded, child1State>>

Child1End ==
    /\ child1State = "started"
    /\ child1State' = "ended"
    /\ IF "ch1" \in activeIds THEN
          /\ activeIds' = activeIds \ {"ch1"}
          /\ rootPending' = rootPending - 1
          /\ rootExists' = IF rootEnded /\ (rootPending - 1 = 0) THEN FALSE ELSE rootExists
       ELSE
          UNCHANGED <<activeIds, rootPending, rootExists>>
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   toolSettledAs, lateImgAdded, parentEnded, rootEnded,
                   child2State, child2Id, lateArchiveWrite>>

Child2End ==
    /\ child2State = "started"
    /\ child2State' = "ended"
    /\ IF child2Id \in activeIds THEN
          /\ activeIds' = activeIds \ {child2Id}
          /\ rootPending' = rootPending - 1
          /\ rootExists' = IF rootEnded /\ (rootPending - 1 = 0) THEN FALSE ELSE rootExists
       ELSE
          \* Current HEAD (nested-capture.ts:28): `if (!call) return;` -> skips state.pending--!
          UNCHANGED <<activeIds, rootPending, rootExists>>
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   toolSettledAs, lateImgAdded, parentEnded, rootEnded,
                   child1State, child2Id, lateArchiveWrite>>

ParentToolResult ==
    /\ ~parentEnded
    /\ parentEnded' = TRUE
    /\ IF rootExists THEN
          /\ rootEnded' = TRUE
          /\ rootExists' = IF rootPending = 0 THEN FALSE ELSE TRUE
       ELSE
          UNCHANGED <<rootEnded, rootExists>>
    /\ UNCHANGED <<limActive, limWaitQ, limPC, execFinished, trackerClosed, callAborted,
                   toolSettledAs, lateImgAdded, rootPending, activeIds,
                   child1State, child2State, child2Id, lateArchiveWrite>>

TerminalDone ==
    /\ \A c \in Callers : limPC[c] = "done"
    /\ trackerClosed /\ child1State = "ended" /\ child2State = "ended" /\ parentEnded
    /\ UNCHANGED vars

Next ==
    \/ \E c \in Callers : LimEnter(c)
    \/ \E c \in Callers : LimFinish(c)
    \/ \E c \in Callers : LimResumeWoken(c)
    \/ ExecFinishSync
    \/ ToolSettleOnAbort
    \/ TrackerCloseFinally
    \/ LateGenerateImage
    \/ Child1Start
    \/ \E id \in ChildIds : Child2Start(id)
    \/ Child1End
    \/ Child2End
    \/ ParentToolResult
    \/ TerminalDone

Fairness ==
    /\ \A c \in Callers : WF_vars(LimEnter(c)) /\ WF_vars(LimFinish(c)) /\ WF_vars(LimResumeWoken(c))
    /\ WF_vars(ExecFinishSync) /\ WF_vars(TrackerCloseFinally)
    /\ WF_vars(Child1Start) /\ WF_vars(Child1End) /\ WF_vars(Child2End) /\ WF_vars(ParentToolResult)

Spec == Init /\ [][Next]_vars /\ Fairness

\* --- Safety Invariants ---
LimiterCapRespected == limActive <= Limit
NoAbortMisclassifiedAsError == toolSettledAs # "error"
NoPostCloseImageMutation == ~lateImgAdded
NoLateNestedAfterParentEnd == ~lateArchiveWrite

\* --- Temporal Liveness ---
\* After all children and parent end, `roots` Map MUST be completely drained (no leak!)
RootsEventuallyDrained ==
    (child1State = "ended" /\ child2State = "ended" /\ parentEnded) ~> (~rootExists /\ rootPending = 0)
====
