---------------- MODULE TuiToolReconcile ----------------
\* Boundary 1: Host <-> Rust TUI live tool lifecycle, control/data lane split,
\* entry.link rebinding, and multi-chunk body.part rehydration.
\* Source mapping:
\*   - src/tui-host/host-server.ts (control lane run.settled vs data lane tool.*)
\*   - native/tui/crates/metis-tui-app/src/store.rs (apply_envelope, settled_runs)
\*   - native/tui/crates/metis-tui-app/src/history/store.rs
\*     (apply_tool_started, apply_tool_finished, apply_entry_link,
\*      mark_live_settled_with_outcome, take_needed_tool_expansions_in_viewport,
\*      apply_body_part, fail_body_request)
EXTENDS Naturals, FiniteSets

CONSTANTS
    CheckSettledOnToolStart,      \* TRUE: ignore data-lane tool.started if run already settled
    SettleToolsOnRunSettled,      \* TRUE: mark_live_settled transitions Running tools to Aborted
    RequireExactOffsetAndReqId,   \* TRUE: apply_body_part checks req_id == active & offset == expected
    RequireDurabilityBeforeBody   \* TRUE: body.part requires entry.link (durability = Some) first

VARIABLES
    \* Host-side emission state for 1 run with 1 tool call (has placeholder image, 2 chunks on disk)
    hostToolStarted,      \* FALSE -> TRUE (queued onto data lane)
    hostToolFinished,     \* FALSE -> TRUE (queued onto data lane)
    hostEntryLinked,      \* FALSE -> TRUE (queued onto data lane)
    hostRunSettled,       \* FALSE -> TRUE (queued onto control lane)
    hostAborted,          \* TRUE if run aborted mid-tool (no tool.finished emitted)

    \* Wire queues (Control lane can overtake Data lane)
    dataQ,                \* subset of {"tool.started", "tool.finished", "entry.link"} in-flight
    ctrlSettledInFlight,  \* TRUE if run.settled is in-flight on control lane

    \* TUI DocStore state
    tuiRunSettled,        \* run in settled_runs
    cardExists,           \* tool card created in DocStore
    cardLive,             \* entry.is_live
    cardStatus,           \* "none" | "running" | "finished" | "aborted"
    cardDurable,          \* entry.durability.is_some() (TRUE after entry.link)
    cardHasBodyRef,       \* entry.body_ref.is_some()
    imgPending,           \* needs_image_rehydration()
    imgExhausted,         \* image_rehydration_exhausted
    imgHydrated,          \* image bytes actually restored cleanly

    \* Multi-chunk body.part state (2 chunks: offset 0, offset 1)
    nextReqId,            \* monotonic req_id (1..3)
    activeReqId,          \* 0 = none, else current expected req_id
    cancelsUsed,          \* 0..1 bounded viewport scroll-off cancels
    pendingBufOff,        \* expected_off in pending_body_chunks: 0 | 1 | 2
    bufCorrupt,           \* TRUE if non-contiguous / cross-request chunk concatenated
    inFlightChunks        \* set of [req: 1..2, off: 0..1, ok: BOOLEAN]

vars == <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
          dataQ, ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
          cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
          nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

DataMsgs == {"tool.started", "tool.finished", "entry.link"}
ChunkRecs == [req: 1..2, off: 0..1, ok: BOOLEAN]

TypeOK ==
    /\ hostToolStarted \in BOOLEAN /\ hostToolFinished \in BOOLEAN
    /\ hostEntryLinked \in BOOLEAN /\ hostRunSettled \in BOOLEAN /\ hostAborted \in BOOLEAN
    /\ dataQ \subseteq DataMsgs /\ ctrlSettledInFlight \in BOOLEAN
    /\ tuiRunSettled \in BOOLEAN /\ cardExists \in BOOLEAN /\ cardLive \in BOOLEAN
    /\ cardStatus \in {"none", "running", "finished", "aborted"}
    /\ cardDurable \in BOOLEAN /\ cardHasBodyRef \in BOOLEAN
    /\ imgPending \in BOOLEAN /\ imgExhausted \in BOOLEAN /\ imgHydrated \in BOOLEAN
    /\ nextReqId \in 1..3 /\ activeReqId \in 0..2 /\ cancelsUsed \in 0..1
    /\ pendingBufOff \in 0..2 /\ bufCorrupt \in BOOLEAN
    /\ inFlightChunks \subseteq ChunkRecs

Init ==
    /\ hostToolStarted = FALSE /\ hostToolFinished = FALSE
    /\ hostEntryLinked = FALSE /\ hostRunSettled = FALSE /\ hostAborted = FALSE
    /\ dataQ = {} /\ ctrlSettledInFlight = FALSE
    /\ tuiRunSettled = FALSE /\ cardExists = FALSE /\ cardLive = FALSE
    /\ cardStatus = "none" /\ cardDurable = FALSE /\ cardHasBodyRef = FALSE
    /\ imgPending = FALSE /\ imgExhausted = FALSE /\ imgHydrated = FALSE
    /\ nextReqId = 1 /\ activeReqId = 0 /\ cancelsUsed = 0 /\ pendingBufOff = 0
    /\ bufCorrupt = FALSE /\ inFlightChunks = {}

\* --- Host emissions ---
HostEmitToolStart ==
    /\ ~hostToolStarted /\ ~hostRunSettled
    /\ hostToolStarted' = TRUE
    /\ dataQ' = dataQ \cup {"tool.started"}
    /\ UNCHANGED <<hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

HostEmitToolFinish ==
    /\ hostToolStarted /\ ~hostToolFinished /\ ~hostAborted /\ ~hostRunSettled
    /\ hostToolFinished' = TRUE
    /\ dataQ' = dataQ \cup {"tool.finished"}
    /\ UNCHANGED <<hostToolStarted, hostEntryLinked, hostRunSettled, hostAborted,
                   ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

HostEmitEntryLink ==
    /\ hostToolFinished /\ ~hostEntryLinked
    /\ hostEntryLinked' = TRUE
    /\ dataQ' = dataQ \cup {"entry.link"}
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostRunSettled, hostAborted,
                   ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

\* Host finishes normally after entry.link, OR aborts mid-tool without tool.finished
HostEmitRunSettledNormal ==
    /\ hostEntryLinked /\ ~hostRunSettled
    /\ hostRunSettled' = TRUE /\ ctrlSettledInFlight' = TRUE
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostAborted,
                   dataQ, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

HostEmitRunSettledAbort ==
    /\ hostToolStarted /\ ~hostToolFinished /\ ~hostRunSettled
    /\ hostAborted' = TRUE /\ hostRunSettled' = TRUE /\ ctrlSettledInFlight' = TRUE
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked,
                   dataQ, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

\* --- TUI delivery: FIFO within Data lane, Control lane can overtake Data lane ---
TuiRecvToolStart ==
    /\ "tool.started" \in dataQ
    /\ dataQ' = dataQ \ {"tool.started"}
    /\ IF CheckSettledOnToolStart /\ tuiRunSettled
       \* Control-lane run.settled overtook Data-lane tool.started:
       \* MUST still materialize the card (so normal tool.finished + entry.link aren't lost!),
       \* but MUST keep cardLive = FALSE and cardStatus = "aborted" (non-running) unless tool.finished arrives.
       THEN /\ cardExists' = TRUE /\ cardLive' = FALSE /\ cardStatus' = "aborted"
       ELSE /\ cardExists' = TRUE /\ cardLive' = TRUE /\ cardStatus' = "running"
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   ctrlSettledInFlight, tuiRunSettled, cardDurable, cardHasBodyRef,
                   imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

TuiRecvToolFinish ==
    /\ "tool.finished" \in dataQ /\ "tool.started" \notin dataQ
    /\ dataQ' = dataQ \ {"tool.finished"}
    /\ IF cardExists
       THEN /\ cardLive' = FALSE /\ cardStatus' = "finished"
            /\ cardHasBodyRef' = TRUE /\ imgPending' = TRUE
       ELSE UNCHANGED <<cardLive, cardStatus, cardHasBodyRef, imgPending>>
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   ctrlSettledInFlight, tuiRunSettled, cardExists, cardDurable,
                   imgExhausted, imgHydrated, nextReqId, activeReqId, cancelsUsed, pendingBufOff,
                   bufCorrupt, inFlightChunks>>

TuiRecvEntryLink ==
    /\ "entry.link" \in dataQ /\ "tool.finished" \notin dataQ
    /\ dataQ' = dataQ \ {"entry.link"}
    /\ IF cardExists THEN cardDurable' = TRUE ELSE UNCHANGED cardDurable
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

\* Control lane: mark_live_settled_with_outcome (history/store.rs:1492-1557)
TuiRecvRunSettled ==
    /\ ctrlSettledInFlight
    /\ ctrlSettledInFlight' = FALSE
    /\ tuiRunSettled' = TRUE
    /\ cardLive' = FALSE
    /\ cardStatus' = IF SettleToolsOnRunSettled /\ cardStatus = "running"
                     THEN "aborted" ELSE cardStatus
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   dataQ, cardExists, cardDurable, cardHasBodyRef,
                   imgPending, imgExhausted, imgHydrated,
                   nextReqId, activeReqId, cancelsUsed, pendingBufOff, bufCorrupt, inFlightChunks>>

\* --- TUI body.part rehydration (take_needed_tool_expansions + apply_body_part) ---
\* Current HEAD (store.rs:2245): allows durability=None if body_ref.is_some()!
\* Host returns ok=FALSE ("Entry not found") if requested before entry.link (cardDurable=FALSE).
TuiStartBodyRehydrate ==
    /\ cardExists /\ imgPending /\ ~imgExhausted /\ ~imgHydrated
    /\ activeReqId = 0 /\ nextReqId <= 2
    /\ IF RequireDurabilityBeforeBody THEN cardDurable ELSE cardHasBodyRef
    /\ activeReqId' = nextReqId
    /\ nextReqId' = nextReqId + 1
    /\ pendingBufOff' = 0
    /\ inFlightChunks' = inFlightChunks \cup {[req |-> nextReqId, off |-> 0, ok |-> cardDurable]}
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   dataQ, ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated, cancelsUsed, bufCorrupt>>

\* Viewport scroll-off cancels in-flight body.part request (op.cancel),
\* but host body.part is sync so already-dispatched chunks remain inFlightChunks!
TuiCancelBodyRehydrate ==
    /\ activeReqId # 0 /\ cancelsUsed < 1
    /\ activeReqId' = 0
    /\ cancelsUsed' = cancelsUsed + 1
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   dataQ, ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, imgPending, imgExhausted, imgHydrated,
                   nextReqId, pendingBufOff, bufCorrupt, inFlightChunks>>

\* Deliver a chunk (or error if ok=FALSE -> fail_body_request)
TuiRecvBodyChunk(c) ==
    /\ c \in inFlightChunks
    /\ IF ~c.ok THEN
          \* fail_body_request (store.rs:2275-2287): checks has_pending_image_rehydration()
          \* (which requires cardDurable = TRUE, mod.rs:381)! So if entry.link arrived while
          \* the pre-link error was in flight, this poisons image_rehydration_exhausted = TRUE!
          /\ inFlightChunks' = inFlightChunks \ {c}
          /\ IF activeReqId = c.req THEN activeReqId' = 0 ELSE UNCHANGED activeReqId
          /\ IF cardDurable THEN imgExhausted' = TRUE ELSE UNCHANGED imgExhausted
          /\ UNCHANGED <<pendingBufOff, bufCorrupt, imgPending, imgHydrated>>
       ELSE IF RequireExactOffsetAndReqId /\ (c.req # activeReqId \/ c.off # pendingBufOff) THEN
          \* Guarded: ignore stale or non-contiguous chunk
          /\ inFlightChunks' = inFlightChunks \ {c}
          /\ UNCHANGED <<activeReqId, pendingBufOff, bufCorrupt, imgPending, imgExhausted, imgHydrated>>
       ELSE
          \* store.rs:1590-1607: if off=0 clears buf; accepts off >= expected_off!
          LET baseOff == IF c.off = 0 THEN 0 ELSE pendingBufOff
              progressed == c.off >= baseOff
              skipped == progressed /\ (c.off > baseOff)
              newOff == IF progressed THEN c.off + 1 ELSE baseOff
              isEof == (c.off = 1)
          IN /\ IF ~isEof /\ progressed THEN
                   \* Chunk 0 arrived -> schedule continuation chunk 1 for same req
                   /\ pendingBufOff' = newOff
                   /\ inFlightChunks' = (inFlightChunks \ {c}) \cup {[req |-> c.req, off |-> 1, ok |-> TRUE]}
                   /\ UNCHANGED <<activeReqId, bufCorrupt, imgPending, imgExhausted, imgHydrated>>
                ELSE
                   \* EOF (chunk 1) or stalled -> attempt JSON parse
                   /\ inFlightChunks' = inFlightChunks \ {c}
                   /\ IF activeReqId = c.req THEN activeReqId' = 0 ELSE UNCHANGED activeReqId
                   /\ pendingBufOff' = 0
                   /\ IF skipped \/ (baseOff # 1) THEN
                         /\ bufCorrupt' = TRUE
                         /\ imgExhausted' = TRUE
                         /\ UNCHANGED <<imgPending, imgHydrated>>
                      ELSE
                         /\ imgHydrated' = TRUE
                         /\ imgPending' = FALSE
                         /\ imgExhausted' = TRUE
                         /\ UNCHANGED bufCorrupt
    /\ UNCHANGED <<hostToolStarted, hostToolFinished, hostEntryLinked, hostRunSettled, hostAborted,
                   dataQ, ctrlSettledInFlight, tuiRunSettled, cardExists, cardLive, cardStatus,
                   cardDurable, cardHasBodyRef, nextReqId, cancelsUsed>>

\* Stutter/terminal self-loop once run settled & all queues drained so TLC doesn't flag benign terminal state as deadlock
TerminalDone ==
    /\ hostRunSettled /\ ~ctrlSettledInFlight /\ dataQ = {} /\ inFlightChunks = {}
    /\ activeReqId = 0 /\ (~imgPending \/ imgExhausted \/ imgHydrated)
    /\ UNCHANGED vars

Next ==
    \/ HostEmitToolStart
    \/ HostEmitToolFinish
    \/ HostEmitEntryLink
    \/ HostEmitRunSettledNormal
    \/ HostEmitRunSettledAbort
    \/ TuiRecvToolStart
    \/ TuiRecvToolFinish
    \/ TuiRecvEntryLink
    \/ TuiRecvRunSettled
    \/ TuiStartBodyRehydrate
    \/ TuiCancelBodyRehydrate
    \/ \E c \in inFlightChunks : TuiRecvBodyChunk(c)
    \/ TerminalDone

Fairness ==
    /\ WF_vars(HostEmitToolStart)
    /\ WF_vars(HostEmitToolFinish)
    /\ WF_vars(HostEmitEntryLink)
    /\ WF_vars(HostEmitRunSettledNormal)
    /\ WF_vars(TuiRecvToolStart)
    /\ WF_vars(TuiRecvToolFinish)
    /\ WF_vars(TuiRecvEntryLink)
    /\ WF_vars(TuiRecvRunSettled)
    /\ WF_vars(TuiStartBodyRehydrate)
    /\ \A c \in ChunkRecs : WF_vars(TuiRecvBodyChunk(c))

Spec == Init /\ [][Next]_vars /\ Fairness

\* --- Safety Invariants ---
\* 1. Late data-lane tool.started must never create an is_live card after run.settled
NoZombieLiveAfterSettled ==
    tuiRunSettled => ~cardLive

\* 2. Multi-chunk reassembly must never concatenate non-contiguous / stale-request chunks
NoCorruptBodyChunkMerge ==
    ~bufCorrupt

\* 3. Pre-entry.link tool must never be permanently poisoned with image_rehydration_exhausted before hydration
NoPrematureImageExhaustion ==
    imgExhausted => imgHydrated

\* --- Temporal Liveness ---
\* 4. Once a run settles (including mid-tool abort), no tool card stays Running forever
EventuallySettledNotRunning ==
    <>(tuiRunSettled /\ cardStatus # "running")

\* 5. On a normal finished run, placeholder images eventually hydrate cleanly
EventuallyHydratedOnNormal ==
    hostToolFinished ~> imgHydrated
====
