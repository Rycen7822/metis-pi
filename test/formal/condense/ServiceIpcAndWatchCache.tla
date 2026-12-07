---- MODULE ServiceIpcAndWatchCache ----
EXTENDS Naturals, FiniteSets

\* Boundary 5: Native Service IPC Daemons + NativeHelperClient + Semantic ScopeWatcher & Quota Cache
\* Source mapping:
\*   - src/neural-search/semantic/src/source/watch.rs (verify L516-589, ScopeWatchCache::verify L610-637)
\*   - src/neural-search/semantic/src/index/storage.rs (measure_usage_except L513-549, IndexLease::drop L683-689)
\*   - native/services/crates/metis-helper/src/ipc.rs (UDS bind L87-109, idle unlink L145-162)
\*   - src/native-helper/client.ts (requestOverIpc L318-373, attachSocket L511, handleSocketTermination L544-552)

CONSTANTS
    GuardWatchInvalidateOnCancel, \* Fix 2.1: invalidate watcher & remove from cache if verify() exits on cancellation after drain_dirty()
    GuardQuotaDropLockOrIgnore,   \* Fix 2.2: tolerate ENOENT in quota scan or lock quota.lock in IndexLease::drop
    GuardDaemonStartupAndInode,   \* Fix 4.1: hold startup flock & verify inode before fs::remove_file(sock)
    GuardDetachSocketOnFallback,  \* Fix 4.2: detach old socket (clear this.socket) before spawning fallback child
    GuardIdleTimerAfterAbort      \* Fix 4.3: schedule idle timer / unref socket when ensureSocket() resolves with pending.size === 0

VARIABLES
    \* Semantic ScopeWatcher & Quota Cache
    fileVersion,            \* 1..2
    inotifyDirty,           \* BOOLEAN
    watcherValid,           \* BOOLEAN
    watcherCached,          \* BOOLEAN
    s1PC,                   \* "idle" | "drained" | "cancelled" | "done"
    s2StaleHit,             \* BOOLEAN
    quotaHolderPC,          \* "idle" | "enumerated" | "done"
    leaseFileExists,        \* BOOLEAN
    quotaEnoentFail,        \* BOOLEAN

    \* Unix Daemon Socket + NativeHelperClient
    sockOwner,              \* 0 = absent, 99 = stale, 1 = daemon1, 2 = daemon2
    d1PC,                   \* "init" | "saw_stale" | "serving" | "exiting" | "dead"
    d2PC,                   \* "init" | "saw_stale" | "serving" | "dead"
    startupLockHeldBy,      \* 0 | 1 | 2
    splitBrainOrUnlinked,   \* BOOLEAN

    cliSocketState,         \* "none" | "connecting" | "attached_live" | "half_closed" | "closed"
    cliSocketDetached,      \* BOOLEAN (this.socket cleared before fallback child starts)
    cliChildActive,         \* BOOLEAN
    cliPendingReq,          \* "none" | "over_ipc" | "over_child" | "aborted" | "done"
    cliSocketRefd,          \* BOOLEAN
    cliIdleTimerArmed,      \* BOOLEAN
    cliDualTransportCorrupt,\* BOOLEAN
    cliLeakedRefdSocket     \* BOOLEAN

watchVars == <<fileVersion, inotifyDirty, watcherValid, watcherCached, s1PC, s2StaleHit,
               quotaHolderPC, leaseFileExists, quotaEnoentFail>>
ipcVars == <<sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
             cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq, cliSocketRefd,
             cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>
vars == <<watchVars, ipcVars>>

TypeOK ==
    /\ fileVersion \in {1, 2}
    /\ inotifyDirty \in BOOLEAN
    /\ watcherValid \in BOOLEAN
    /\ watcherCached \in BOOLEAN
    /\ s1PC \in {"idle", "drained", "cancelled", "done"}
    /\ s2StaleHit \in BOOLEAN
    /\ quotaHolderPC \in {"idle", "enumerated", "done"}
    /\ leaseFileExists \in BOOLEAN
    /\ quotaEnoentFail \in BOOLEAN
    /\ sockOwner \in {0, 1, 2, 99}
    /\ d1PC \in {"init", "saw_stale", "serving", "exiting", "dead"}
    /\ d2PC \in {"init", "saw_stale", "serving", "dead"}
    /\ startupLockHeldBy \in {0, 1, 2}
    /\ splitBrainOrUnlinked \in BOOLEAN
    /\ cliSocketState \in {"none", "connecting", "attached_live", "half_closed", "closed"}
    /\ cliSocketDetached \in BOOLEAN
    /\ cliChildActive \in BOOLEAN
    /\ cliPendingReq \in {"none", "over_ipc", "over_child", "aborted", "done"}
    /\ cliSocketRefd \in BOOLEAN
    /\ cliIdleTimerArmed \in BOOLEAN
    /\ cliDualTransportCorrupt \in BOOLEAN
    /\ cliLeakedRefdSocket \in BOOLEAN

Init ==
    /\ fileVersion = 1
    /\ inotifyDirty = FALSE
    /\ watcherValid = TRUE
    /\ watcherCached = TRUE
    /\ s1PC = "idle"
    /\ s2StaleHit = FALSE
    /\ quotaHolderPC = "idle"
    /\ leaseFileExists = TRUE
    /\ quotaEnoentFail = FALSE
    /\ sockOwner = 99
    /\ d1PC = "init"
    /\ d2PC = "init"
    /\ startupLockHeldBy = 0
    /\ splitBrainOrUnlinked = FALSE
    /\ cliSocketState = "none"
    /\ cliSocketDetached = FALSE
    /\ cliChildActive = FALSE
    /\ cliPendingReq = "none"
    /\ cliSocketRefd = FALSE
    /\ cliIdleTimerArmed = FALSE
    /\ cliDualTransportCorrupt = FALSE
    /\ cliLeakedRefdSocket = FALSE

\* --- Semantic ScopeWatcher & Quota Cache ---
UserEditsFile ==
    /\ fileVersion = 1
    /\ fileVersion' = 2
    /\ inotifyDirty' = TRUE
    /\ UNCHANGED <<watcherValid, watcherCached, s1PC, s2StaleHit,
                   quotaHolderPC, leaseFileExists, quotaEnoentFail, ipcVars>>

S1_DrainDirty ==
    /\ s1PC = "idle"
    /\ watcherCached /\ watcherValid
    /\ inotifyDirty
    /\ inotifyDirty' = FALSE
    /\ s1PC' = "drained"
    /\ UNCHANGED <<fileVersion, watcherValid, watcherCached, s2StaleHit,
                   quotaHolderPC, leaseFileExists, quotaEnoentFail, ipcVars>>

S1_CancelAfterDrain ==
    /\ s1PC = "drained"
    /\ s1PC' = "cancelled"
    /\ IF GuardWatchInvalidateOnCancel
       THEN /\ watcherValid' = FALSE
            /\ watcherCached' = FALSE
       ELSE UNCHANGED <<watcherValid, watcherCached>>
    /\ UNCHANGED <<fileVersion, inotifyDirty, s2StaleHit,
                   quotaHolderPC, leaseFileExists, quotaEnoentFail, ipcVars>>

S2_Verify ==
    /\ s1PC = "cancelled"
    /\ ~s2StaleHit
    /\ s1PC' = "done"
    /\ s2StaleHit' = (watcherCached /\ watcherValid /\ ~inotifyDirty /\ fileVersion = 2)
    /\ UNCHANGED <<fileVersion, inotifyDirty, watcherValid, watcherCached,
                   quotaHolderPC, leaseFileExists, quotaEnoentFail, ipcVars>>

Quota_Enumerate ==
    /\ quotaHolderPC = "idle"
    /\ leaseFileExists
    /\ quotaHolderPC' = "enumerated"
    /\ UNCHANGED <<fileVersion, inotifyDirty, watcherValid, watcherCached, s1PC, s2StaleHit,
                   leaseFileExists, quotaEnoentFail, ipcVars>>

Lease_DropUnlink ==
    /\ leaseFileExists
    /\ (~GuardQuotaDropLockOrIgnore \/ quotaHolderPC # "enumerated")
    /\ leaseFileExists' = FALSE
    /\ UNCHANGED <<fileVersion, inotifyDirty, watcherValid, watcherCached, s1PC, s2StaleHit,
                   quotaHolderPC, quotaEnoentFail, ipcVars>>

Quota_InspectEntry ==
    /\ quotaHolderPC = "enumerated"
    /\ quotaHolderPC' = "done"
    /\ quotaEnoentFail' = (~leaseFileExists /\ ~GuardQuotaDropLockOrIgnore)
    /\ UNCHANGED <<fileVersion, inotifyDirty, watcherValid, watcherCached, s1PC, s2StaleHit,
                   leaseFileExists, ipcVars>>

\* --- Unix Daemon Startup & Idle-Unlink Race ---
D1_ProbeStale ==
    /\ d1PC = "init"
    /\ sockOwner = 99
    /\ (~GuardDaemonStartupAndInode \/ startupLockHeldBy = 0)
    /\ startupLockHeldBy' = IF GuardDaemonStartupAndInode THEN 1 ELSE 0
    /\ d1PC' = "saw_stale"
    /\ UNCHANGED <<watchVars, sockOwner, d2PC, splitBrainOrUnlinked,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

D2_ProbeStale ==
    /\ d2PC = "init"
    /\ sockOwner = 99
    /\ (~GuardDaemonStartupAndInode \/ startupLockHeldBy = 0)
    /\ startupLockHeldBy' = IF GuardDaemonStartupAndInode THEN 2 ELSE 0
    /\ d2PC' = "saw_stale"
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, splitBrainOrUnlinked,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

D1_UnlinkAndBind ==
    /\ d1PC = "saw_stale"
    /\ d1PC' = "serving"
    /\ splitBrainOrUnlinked' = (sockOwner = 2 \/ d2PC = "serving")
    /\ sockOwner' = 1
    /\ startupLockHeldBy' = IF startupLockHeldBy = 1 THEN 0 ELSE startupLockHeldBy
    /\ UNCHANGED <<watchVars, d2PC,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

D2_UnlinkAndBind ==
    /\ d2PC = "saw_stale"
    /\ d2PC' = "serving"
    /\ splitBrainOrUnlinked' = (sockOwner = 1 \/ d1PC = "serving")
    /\ sockOwner' = 2
    /\ startupLockHeldBy' = IF startupLockHeldBy = 2 THEN 0 ELSE startupLockHeldBy
    /\ UNCHANGED <<watchVars, d1PC,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

D1_IdleBeginExit ==
    /\ d1PC = "serving"
    /\ d1PC' = "exiting"
    /\ UNCHANGED <<watchVars, sockOwner, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

D2_TakeoverDuringD1Exit ==
    /\ d1PC = "exiting"
    /\ d2PC = "init"
    /\ (~GuardDaemonStartupAndInode \/ startupLockHeldBy = 0)
    /\ d2PC' = "serving"
    /\ sockOwner' = 2
    /\ UNCHANGED <<watchVars, d1PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

D1_FinishExitUnlink ==
    /\ d1PC = "exiting"
    /\ d1PC' = "dead"
    /\ IF GuardDaemonStartupAndInode
       THEN /\ sockOwner' = IF sockOwner = 1 THEN 0 ELSE sockOwner
            /\ UNCHANGED splitBrainOrUnlinked
       ELSE /\ splitBrainOrUnlinked' = (sockOwner = 2)
            /\ sockOwner' = 0
    /\ UNCHANGED <<watchVars, d2PC, startupLockHeldBy,
                   cliSocketState, cliSocketDetached, cliChildActive, cliPendingReq,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

\* --- NativeHelperClient Dual-Transport & Abort Ref-Leak ---
Cli_StartReqConnect ==
    /\ cliPendingReq = "none"
    /\ cliSocketState = "none"
    /\ cliPendingReq' = "over_ipc"
    /\ cliSocketState' = "connecting"
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketDetached, cliChildActive, cliSocketRefd, cliIdleTimerArmed,
                   cliDualTransportCorrupt, cliLeakedRefdSocket>>

Cli_AbortDuringConnect ==
    /\ cliPendingReq = "over_ipc"
    /\ cliSocketState = "connecting"
    /\ cliPendingReq' = "aborted"
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketState, cliSocketDetached, cliChildActive, cliSocketRefd,
                   cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

Cli_ConnectResolves ==
    /\ cliSocketState = "connecting"
    /\ cliSocketState' = "attached_live"
    /\ IF cliPendingReq = "aborted"
       THEN IF GuardIdleTimerAfterAbort
            THEN /\ cliSocketRefd' = FALSE
                 /\ cliIdleTimerArmed' = TRUE
                 /\ UNCHANGED cliLeakedRefdSocket
            ELSE /\ cliSocketRefd' = TRUE
                 /\ cliIdleTimerArmed' = FALSE
                 /\ cliLeakedRefdSocket' = TRUE
       ELSE /\ cliSocketRefd' = TRUE
            /\ UNCHANGED <<cliIdleTimerArmed, cliLeakedRefdSocket>>
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketDetached, cliChildActive, cliPendingReq, cliDualTransportCorrupt>>

Cli_SocketHalfCloseAndFallback ==
    /\ cliSocketState = "attached_live"
    /\ cliPendingReq = "over_ipc"
    /\ cliPendingReq' = "over_child"
    /\ cliChildActive' = TRUE
    /\ cliSocketState' = "half_closed"
    /\ cliSocketDetached' = GuardDetachSocketOnFallback
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketRefd, cliIdleTimerArmed, cliDualTransportCorrupt, cliLeakedRefdSocket>>

Cli_SocketDelayedClose ==
    /\ cliSocketState = "half_closed"
    /\ cliSocketState' = "closed"
    /\ cliSocketRefd' = FALSE
    /\ IF cliSocketDetached
       THEN \* Guarded: handleSocketTermination checks `if (this.socket !== socket) return;` -> safe no-op!
            UNCHANGED <<cliDualTransportCorrupt, cliPendingReq>>
       ELSE \* Bug 4.2: wipes shared stdoutBuffer & rejectAllPending() while child handles request!
            /\ cliDualTransportCorrupt' = (cliChildActive /\ cliPendingReq = "over_child")
            /\ cliPendingReq' = IF cliPendingReq = "over_child" THEN "done" ELSE cliPendingReq
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketDetached, cliChildActive, cliIdleTimerArmed, cliLeakedRefdSocket>>

Cli_ReqComplete ==
    /\ cliPendingReq \in {"over_ipc", "over_child"}
    /\ (cliSocketState = "attached_live" \/ cliChildActive)
    /\ cliPendingReq' = "done"
    /\ cliSocketRefd' = FALSE
    /\ cliIdleTimerArmed' = TRUE
    /\ UNCHANGED <<watchVars, sockOwner, d1PC, d2PC, startupLockHeldBy, splitBrainOrUnlinked,
                   cliSocketState, cliSocketDetached, cliChildActive, cliDualTransportCorrupt, cliLeakedRefdSocket>>

Quiescent ==
    /\ s1PC \in {"idle", "done"}
    /\ quotaHolderPC \in {"idle", "done"}
    /\ d1PC \in {"init", "serving", "dead"}
    /\ d2PC \in {"init", "serving", "dead"}
    /\ cliSocketState \notin {"connecting", "half_closed"}
    /\ cliPendingReq \in {"none", "aborted", "done"}

StutterWhenQuiescent ==
    /\ Quiescent
    /\ UNCHANGED vars

Next ==
    \/ UserEditsFile
    \/ S1_DrainDirty
    \/ S1_CancelAfterDrain
    \/ S2_Verify
    \/ Quota_Enumerate
    \/ Lease_DropUnlink
    \/ Quota_InspectEntry
    \/ D1_ProbeStale
    \/ D2_ProbeStale
    \/ D1_UnlinkAndBind
    \/ D2_UnlinkAndBind
    \/ D1_IdleBeginExit
    \/ D2_TakeoverDuringD1Exit
    \/ D1_FinishExitUnlink
    \/ Cli_StartReqConnect
    \/ Cli_AbortDuringConnect
    \/ Cli_ConnectResolves
    \/ Cli_SocketHalfCloseAndFallback
    \/ Cli_SocketDelayedClose
    \/ Cli_ReqComplete
    \/ StutterWhenQuiescent

Fairness ==
    /\ WF_vars(S1_CancelAfterDrain)
    /\ WF_vars(S2_Verify)
    /\ WF_vars(Quota_InspectEntry)
    /\ WF_vars(D1_UnlinkAndBind)
    /\ WF_vars(D2_UnlinkAndBind)
    /\ WF_vars(D1_FinishExitUnlink)
    /\ WF_vars(Cli_ConnectResolves)
    /\ WF_vars(Cli_SocketDelayedClose)
    /\ WF_vars(Cli_ReqComplete)

Spec == Init /\ [][Next]_vars /\ Fairness

NoStaleWatchCacheHit == ~s2StaleHit
NoQuotaDropEnoent == ~quotaEnoentFail
NoSplitBrainOrLiveSocketUnlink == ~splitBrainOrUnlinked
NoDualTransportCorruption == ~cliDualTransportCorrupt
NoLeakedRefdSocket == ~cliLeakedRefdSocket

Safety ==
    /\ TypeOK
    /\ NoStaleWatchCacheHit
    /\ NoQuotaDropEnoent
    /\ NoSplitBrainOrLiveSocketUnlink
    /\ NoDualTransportCorruption
    /\ NoLeakedRefdSocket

EventuallyConverges ==
    <>(s1PC \in {"idle", "done"} /\ quotaHolderPC \in {"idle", "done"} /\ d1PC # "saw_stale" /\ d1PC # "exiting" /\ d2PC # "saw_stale" /\ cliSocketState \notin {"connecting", "half_closed"} /\ cliPendingReq \in {"none", "aborted", "done"})

Liveness == EventuallyConverges
====
