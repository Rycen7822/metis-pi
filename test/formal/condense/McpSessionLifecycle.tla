---------------- MODULE McpSessionLifecycle ----------------
\* Boundary 4: MCP extension toggle/reset/shutdown + McpServerSession
\* suspend() vs in-flight connectOnce(), scope-change client retirement,
\* and post-suspend stale state overwrites.
\* Source mapping:
\*   - extensions/mcp.ts (toggleServer L82-125, reset L205, session_shutdown L312-314)
\*   - src/mcp/session.ts (authorizationChanged L118-127, getClient L151-167,
\*     connectOnce L268-286, request L380-404, suspend L448-463)
EXTENDS Naturals, FiniteSets

CONSTANTS
    SuspendCancelsOpening,     \* TRUE: suspend() aborts/invalidates in-flight connectOnce()
    RetireOnScopeChange,       \* TRUE: getClient() retires old client instead of killing active RPCs
    RecheckClosedAfterSuspend, \* TRUE: authorizationChanged/request re-check closed/epoch after await suspend()
    CaptureEpochBeforeLoad     \* TRUE: toggleServer captures generation before await load() and re-checks enabled

VARIABLES
    \* Extension-level state (extensions/mcp.ts)
    extGen,           \* generation counter (1..2)
    extShutdown,      \* session_shutdown occurred
    extEnabled,       \* enabledOverrides for server
    togglePC,         \* "idle" | "loading" | "done"
    toggleSnapGen,    \* generation captured by toggleServer
    serverInMap,      \* server inserted into `servers` Map
    orphanServer,     \* TRUE if toggleServer inserted server after shutdown/disable/reset

    \* McpServerSession state (src/mcp/session.ts)
    sessClosed,       \* session.closed
    sessScope,        \* current OAuth scope: 1 | 2
    authScope,        \* external credentials OAuth scope: 1 | 2
    sessState,        \* "disconnected" | "connecting" | "connected" | "needs-auth" | "closed"
    clientScope,      \* 0 = no client, else scope of attached this.client
    opening,          \* FALSE | TRUE (connectOnce in-flight)
    openingScope,     \* scope captured at start of connectOnce
    openingAborted,   \* TRUE if suspend/close invalidated in-flight connectOnce
    activeRpcUses,    \* 0..1 active tool RPC currently using attached client
    rpcKilledMidCall, \* TRUE if getClient() suspended/closed client while activeRpcUses > 0
    authReqPC,        \* "idle" | "suspending" | "done" (request() hit McpAuthRequiredError)
    closedMutated     \* TRUE if closed session had state/catalog overwritten post-suspend

vars == <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
          sessClosed, sessScope, authScope, sessState, clientScope, opening, openingScope,
          openingAborted, activeRpcUses, rpcKilledMidCall, authReqPC, closedMutated>>

TypeOK ==
    /\ extGen \in 1..2 /\ extShutdown \in BOOLEAN /\ extEnabled \in BOOLEAN
    /\ togglePC \in {"idle", "loading", "done"} /\ toggleSnapGen \in 0..2
    /\ serverInMap \in BOOLEAN /\ orphanServer \in BOOLEAN
    /\ sessClosed \in BOOLEAN /\ sessScope \in 1..2 /\ authScope \in 1..2
    /\ sessState \in {"disconnected", "connecting", "connected", "needs-auth", "closed"}
    /\ clientScope \in 0..2 /\ opening \in BOOLEAN /\ openingScope \in 0..2
    /\ openingAborted \in BOOLEAN /\ activeRpcUses \in 0..1
    /\ rpcKilledMidCall \in BOOLEAN
    /\ authReqPC \in {"idle", "suspending", "done"}
    /\ closedMutated \in BOOLEAN

Init ==
    /\ extGen = 1 /\ extShutdown = FALSE /\ extEnabled = TRUE
    /\ togglePC = "idle" /\ toggleSnapGen = 0 /\ serverInMap = FALSE /\ orphanServer = FALSE
    /\ sessClosed = FALSE /\ sessScope = 1 /\ authScope = 1
    /\ sessState = "disconnected" /\ clientScope = 0
    /\ opening = FALSE /\ openingScope = 0 /\ openingAborted = FALSE
    /\ activeRpcUses = 0 /\ rpcKilledMidCall = FALSE
    /\ authReqPC = "idle" /\ closedMutated = FALSE

\* --- Extension toggleServer vs reset / disable / shutdown ---
ToggleStart ==
    /\ togglePC = "idle" /\ ~extShutdown /\ extEnabled /\ ~serverInMap
    /\ togglePC' = "loading"
    /\ toggleSnapGen' = IF CaptureEpochBeforeLoad THEN extGen ELSE 0
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, sessState, clientScope, opening,
                   openingScope, openingAborted, activeRpcUses, rpcKilledMidCall,
                   authReqPC, closedMutated>>

ExtResetOrDisable ==
    /\ extGen = 1 /\ ~extShutdown
    /\ extGen' = 2 /\ extEnabled' = FALSE
    /\ UNCHANGED <<extShutdown, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, sessState, clientScope, opening,
                   openingScope, openingAborted, activeRpcUses, rpcKilledMidCall,
                   authReqPC, closedMutated>>

ToggleFinishLoad ==
    /\ togglePC = "loading"
    /\ togglePC' = "done"
    /\ IF CaptureEpochBeforeLoad /\ (toggleSnapGen # extGen \/ ~extEnabled \/ extShutdown) THEN
          UNCHANGED <<serverInMap, orphanServer>>
       ELSE
          \* Current HEAD (extensions/mcp.ts:97-112): reads `epoch = generation` AFTER `await load()`!
          /\ serverInMap' = TRUE
          /\ orphanServer' = (orphanServer \/ ~extEnabled \/ extShutdown \/ extGen # 1)
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, toggleSnapGen,
                   sessClosed, sessScope, authScope, sessState, clientScope, opening,
                   openingScope, openingAborted, activeRpcUses, rpcKilledMidCall,
                   authReqPC, closedMutated>>

\* --- McpServerSession connectOnce / suspend / authorizationChanged / getClient ---
StartConnect ==
    /\ ~sessClosed /\ ~opening /\ clientScope = 0
    /\ opening' = TRUE
    /\ openingScope' = authScope
    /\ openingAborted' = FALSE
    /\ sessState' = "connecting"
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, clientScope, activeRpcUses,
                   rpcKilledMidCall, authReqPC, closedMutated>>

\* User logs into a different OAuth account/scope externally
ExternalAuthScopeChange ==
    /\ authScope = 1
    /\ authScope' = 2
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, sessState, clientScope, opening, openingScope,
                   openingAborted, activeRpcUses, rpcKilledMidCall, authReqPC, closedMutated>>

\* authorizationChanged() (session.ts:118-127): detects scope != this.scope -> calls suspend()
AuthChangedSuspend ==
    /\ ~sessClosed /\ authScope # sessScope
    /\ sessScope' = authScope
    /\ clientScope' = 0
    /\ sessState' = "disconnected"
    /\ openingAborted' = IF SuspendCancelsOpening /\ opening THEN TRUE ELSE openingAborted
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, authScope, opening, openingScope, activeRpcUses,
                   rpcKilledMidCall, authReqPC, closedMutated>>

\* connectOnce() finishes await client.connect(transport) (session.ts:268-281)
FinishConnect ==
    /\ opening
    /\ opening' = FALSE
    /\ IF sessClosed \/ (SuspendCancelsOpening /\ (openingAborted \/ openingScope # sessScope)) THEN
          \* Guarded: discard stale-credential connection!
          UNCHANGED <<clientScope, sessState>>
       ELSE
          \* Current HEAD: suspend() ignored `this.connecting`, so connectOnce resurrects stale creds!
          /\ clientScope' = openingScope
          /\ sessState' = "connected"
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, openingScope, openingAborted, activeRpcUses,
                   rpcKilledMidCall, authReqPC, closedMutated>>

\* Active tool RPC acquires client (request L384)
RpcBegin ==
    /\ ~sessClosed /\ clientScope # 0 /\ activeRpcUses = 0
    /\ activeRpcUses' = 1
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, sessState, clientScope, opening, openingScope,
                   openingAborted, rpcKilledMidCall, authReqPC, closedMutated>>

RpcEnd ==
    /\ activeRpcUses = 1
    /\ activeRpcUses' = 0
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, sessState, clientScope, opening, openingScope,
                   openingAborted, rpcKilledMidCall, authReqPC, closedMutated>>

\* Concurrent caller calls getClient() when identity.scope != this.scope (session.ts:158)
GetClientScopeMismatch ==
    /\ ~sessClosed /\ clientScope # 0 /\ authScope # sessScope
    /\ clientScope' = 0
    /\ sessScope' = authScope
    /\ sessState' = "disconnected"
    /\ rpcKilledMidCall' = IF RetireOnScopeChange THEN rpcKilledMidCall ELSE (rpcKilledMidCall \/ activeRpcUses > 0)
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, authScope, opening, openingScope, openingAborted, activeRpcUses,
                   authReqPC, closedMutated>>

\* request() catches McpAuthRequiredError and awaits this.suspend() (session.ts:387-390)
AuthErrorStartSuspend ==
    /\ ~sessClosed /\ authReqPC = "idle" /\ clientScope # 0
    /\ authReqPC' = "suspending"
    /\ clientScope' = 0
    /\ sessState' = "disconnected"
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, opening, openingScope, openingAborted,
                   activeRpcUses, rpcKilledMidCall, closedMutated>>

SessionShutdown ==
    /\ ~sessClosed
    /\ sessClosed' = TRUE
    /\ extShutdown' = TRUE
    /\ sessState' = "closed"
    /\ clientScope' = 0
    /\ openingAborted' = TRUE
    /\ UNCHANGED <<extGen, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessScope, authScope, opening, openingScope, activeRpcUses,
                   rpcKilledMidCall, authReqPC, closedMutated>>

AuthErrorFinishSuspend ==
    /\ authReqPC = "suspending"
    /\ authReqPC' = "done"
    /\ IF RecheckClosedAfterSuspend /\ sessClosed THEN
          UNCHANGED <<sessState, closedMutated>>
       ELSE
          \* Current HEAD (session.ts:388): sets this.state = "needs-auth" even if session closed!
          /\ sessState' = "needs-auth"
          /\ closedMutated' = (closedMutated \/ sessClosed)
    /\ UNCHANGED <<extGen, extShutdown, extEnabled, togglePC, toggleSnapGen, serverInMap, orphanServer,
                   sessClosed, sessScope, authScope, clientScope, opening, openingScope,
                   openingAborted, activeRpcUses, rpcKilledMidCall>>

TerminalDone ==
    /\ sessClosed /\ ~opening /\ activeRpcUses = 0
    /\ togglePC \in {"idle", "done"} /\ authReqPC \in {"idle", "done"}
    /\ UNCHANGED vars

Next ==
    \/ ToggleStart
    \/ ExtResetOrDisable
    \/ ToggleFinishLoad
    \/ StartConnect
    \/ ExternalAuthScopeChange
    \/ AuthChangedSuspend
    \/ FinishConnect
    \/ RpcBegin
    \/ RpcEnd
    \/ GetClientScopeMismatch
    \/ AuthErrorStartSuspend
    \/ SessionShutdown
    \/ AuthErrorFinishSuspend
    \/ TerminalDone

Fairness ==
    /\ WF_vars(ToggleFinishLoad)
    /\ WF_vars(FinishConnect)
    /\ WF_vars(RpcEnd)
    /\ WF_vars(AuthErrorFinishSuspend)
    /\ WF_vars(SessionShutdown)

Spec == Init /\ [][Next]_vars /\ Fairness

\* --- Safety Invariants ---
\* 1. An attached connected client must never belong to a stale OAuth scope
NoStaleCredentialResurrection ==
    (clientScope # 0) => (clientScope = sessScope)

\* 2. Scope change in getClient() must never kill active in-flight RPCs
NoActiveRpcKilledOnScopeChange ==
    ~rpcKilledMidCall

\* 3. Closed session must never have its state mutated back to needs-auth
NoPostCloseStateMutation ==
    ~closedMutated /\ (sessClosed => sessState = "closed")

\* 4. Stale toggleServer must never insert an orphaned server after disable/reset/shutdown
NoOrphanToggleServer ==
    ~orphanServer

\* --- Temporal Liveness ---
\* 5. Once session shuts down, in-flight connect/RPC/auth-error tasks drain cleanly
ShutdownEventuallyQuiesces ==
    sessClosed ~> (~opening /\ activeRpcUses = 0 /\ clientScope = 0 /\ sessState = "closed")
====
