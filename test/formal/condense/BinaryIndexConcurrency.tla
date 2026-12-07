---------------- MODULE BinaryIndexConcurrency ----------------
\* Owner: SDK patch0041 (session-binary-index/session-entry-store/session-manager),
\* native/tui metis-session-idx/src/builder.rs, and metis-tui-app/src/app/runtime.rs.
\* Verifies fd snapshot identity & JSONL hydration on index replacement/deletion,
\* complete-line boundary snapping, scan-time rewrite rejection, and session-scoped attach.
EXTENDS Naturals, FiniteSets

CONSTANTS MaxEntries, MaxIdxGen, MaxRewrites, VerifyHeaderOnReopen,
          SnapCompleteLines, VerifyCrcAfterScan, CheckSessionOnAttach

VARIABLES jsonlLen, jsonlEpoch, partialWrite, rewritesDone,
          nextIdxGen, diskIdxGen, inodes,
          bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
          tuiActiveSession, tuiKnownIdxSession,
          nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail

vars == <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone,
          nextIdxGen, diskIdxGen, inodes,
          bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
          tuiActiveSession, tuiKnownIdxSession,
          nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

Sessions == {"A", "B"}
IdxRec(len, hot, ep, bad, part) ==
    [indexedLen |-> len, hotTailStart |-> hot, jsonlEpoch |-> ep, corrupt |-> bad, partialMidLine |-> part]
NullIdx == IdxRec(0, 0, 0, FALSE, FALSE)

Init ==
    /\ jsonlLen = 2 /\ jsonlEpoch = 1 /\ partialWrite = FALSE /\ rewritesDone = 0
    /\ nextIdxGen = 2 /\ diskIdxGen = 1
    /\ inodes = [g \in 1..MaxIdxGen |-> IF g = 1 THEN IdxRec(2, 2, 1, FALSE, FALSE) ELSE NullIdx]
    /\ bState = "idle" /\ bSnapLen = 0 /\ bSnapEpoch = 0 /\ bSnapPartial = FALSE /\ bCorrupt = FALSE
    /\ bTargetSession = "A" /\ tuiActiveSession = "A" /\ tuiKnownIdxSession = "A"
    /\ nState = "unopened" /\ nHotTailOnly = FALSE /\ nIdxGen = 0 /\ nOpenFdGen = 0
    /\ nHotTailStart = 0 /\ nInMemEntries = {} /\ nLostPreTail = FALSE

JsonlBeginPartialAppend ==
    /\ ~partialWrite /\ jsonlLen < MaxEntries /\ partialWrite' = TRUE
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

JsonlFinishAppend ==
    /\ partialWrite /\ jsonlLen' = jsonlLen + 1 /\ partialWrite' = FALSE
    /\ nInMemEntries' = IF nState = "open" THEN nInMemEntries \cup {jsonlLen + 1} ELSE nInMemEntries
    /\ UNCHANGED <<jsonlEpoch, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nLostPreTail>>

ExternalJsonlRewrite ==
    /\ nState = "unopened" /\ ~partialWrite /\ rewritesDone < MaxRewrites
    /\ jsonlEpoch' = jsonlEpoch + 1 /\ rewritesDone' = rewritesDone + 1
    /\ bCorrupt' = (bCorrupt \/ bState = "scanning")
    /\ UNCHANGED <<jsonlLen, partialWrite, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

BuilderStart ==
    /\ bState = "idle" /\ nextIdxGen <= MaxIdxGen
    /\ bState' = "scanning" /\ bSnapEpoch' = jsonlEpoch /\ bCorrupt' = FALSE
    /\ bTargetSession' = tuiActiveSession
    /\ IF partialWrite /\ ~SnapCompleteLines
       THEN bSnapLen' = jsonlLen + 1 /\ bSnapPartial' = TRUE
       ELSE bSnapLen' = jsonlLen /\ bSnapPartial' = FALSE
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

BuilderFinishScan ==
    /\ bState = "scanning" /\ bState' = "ready"
    /\ bCorrupt' = (bCorrupt \/ jsonlEpoch # bSnapEpoch)
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bSnapLen, bSnapEpoch, bSnapPartial, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

BuilderCommit ==
    /\ bState = "ready" /\ nextIdxGen <= MaxIdxGen
    /\ IF VerifyCrcAfterScan /\ (bCorrupt \/ jsonlEpoch # bSnapEpoch)
       THEN /\ bState' = "idle"
            /\ UNCHANGED <<nextIdxGen, diskIdxGen, inodes, tuiKnownIdxSession>>
       ELSE LET newGen == nextIdxGen
                hot == IF bSnapLen >= 3 THEN bSnapLen ELSE 2
            IN /\ diskIdxGen' = newGen /\ nextIdxGen' = newGen + 1 /\ bState' = "idle"
               /\ inodes' = [inodes EXCEPT ![newGen] = IdxRec(bSnapLen, hot, jsonlEpoch, bCorrupt, bSnapPartial)]
               /\ tuiKnownIdxSession' = IF CheckSessionOnAttach /\ bTargetSession # tuiActiveSession
                                        THEN tuiKnownIdxSession ELSE bTargetSession
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone,
                   bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession, tuiActiveSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

DiskIdxInPlaceOverwrite ==
    /\ diskIdxGen # 0 /\ nextIdxGen <= MaxIdxGen
    /\ LET newGen == nextIdxGen
           hot == IF jsonlLen >= 3 THEN jsonlLen ELSE 2
           rec == IdxRec(jsonlLen, hot, jsonlEpoch, FALSE, FALSE)
       IN /\ diskIdxGen' = newGen /\ nextIdxGen' = newGen + 1
          /\ inodes' = [inodes EXCEPT ![diskIdxGen] = rec, ![newGen] = rec]
          /\ nOpenFdGen' = IF nOpenFdGen = diskIdxGen THEN newGen ELSE nOpenFdGen
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nHotTailStart, nInMemEntries, nLostPreTail>>

DiskIdxDeleted ==
    /\ diskIdxGen # 0 /\ diskIdxGen' = 0
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

TuiSwitchSession ==
    /\ tuiActiveSession = "A" /\ tuiActiveSession' = "B" /\ tuiKnownIdxSession' = "B"
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   nState, nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries, nLostPreTail>>

NodeOpen ==
    /\ nState = "unopened" /\ ~partialWrite /\ nState' = "open"
    /\ IF diskIdxGen # 0 /\ inodes[diskIdxGen].jsonlEpoch = jsonlEpoch /\ inodes[diskIdxGen].indexedLen <= jsonlLen
       THEN LET idx == inodes[diskIdxGen]
                hot == IF idx.partialMidLine
                       THEN (idx.hotTailStart .. (idx.indexedLen - 1)) \cup ((idx.indexedLen + 1) .. jsonlLen)
                       ELSE idx.hotTailStart .. jsonlLen
            IN /\ nHotTailOnly' = (idx.hotTailStart > 1) /\ nIdxGen' = diskIdxGen /\ nOpenFdGen' = diskIdxGen
               /\ nHotTailStart' = idx.hotTailStart /\ nInMemEntries' = hot
               /\ nLostPreTail' = (nLostPreTail \/ idx.partialMidLine \/ idx.corrupt)
       ELSE /\ nHotTailOnly' = FALSE /\ nIdxGen' = 0 /\ nOpenFdGen' = 0
            /\ nHotTailStart' = 1 /\ nInMemEntries' = 1 .. jsonlLen /\ nLostPreTail' = nLostPreTail
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession>>

NodeIdleCloseIdxFd ==
    /\ nState = "open" /\ nOpenFdGen # 0 /\ nOpenFdGen' = 0
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession,
                   nState, nHotTailOnly, nIdxGen, nHotTailStart, nInMemEntries, nLostPreTail>>

NodeColdLookup ==
    /\ nState = "open"
    /\ IF ~nHotTailOnly THEN
            /\ nLostPreTail' = (nLostPreTail \/ ~(1 .. jsonlLen \subseteq nInMemEntries))
            /\ UNCHANGED <<nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries>>
       ELSE IF (nOpenFdGen = nIdxGen /\ nOpenFdGen # 0) \/ (nOpenFdGen = 0 /\ diskIdxGen = nIdxGen /\ diskIdxGen # 0) THEN
            LET obs == (1 .. (nHotTailStart - 1)) \cup nInMemEntries
            IN /\ nOpenFdGen' = nIdxGen /\ nLostPreTail' = (nLostPreTail \/ ~(1 .. jsonlLen \subseteq obs))
               /\ UNCHANGED <<nHotTailOnly, nIdxGen, nHotTailStart, nInMemEntries>>
       ELSE IF VerifyHeaderOnReopen THEN
            LET hydrated == (1 .. jsonlLen) \cup nInMemEntries
            IN /\ nHotTailOnly' = FALSE /\ nIdxGen' = 0 /\ nOpenFdGen' = 0 /\ nHotTailStart' = 1
               /\ nInMemEntries' = hydrated /\ nLostPreTail' = (nLostPreTail \/ ~(1 .. jsonlLen \subseteq hydrated))
       ELSE /\ nLostPreTail' = (nLostPreTail \/ ~(1 .. jsonlLen \subseteq nInMemEntries))
            /\ UNCHANGED <<nHotTailOnly, nIdxGen, nOpenFdGen, nHotTailStart, nInMemEntries>>
    /\ UNCHANGED <<jsonlLen, jsonlEpoch, partialWrite, rewritesDone, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bCorrupt, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession, nState>>

NodeWriteToFile ==
    /\ nState = "open" /\ ~partialWrite /\ rewritesDone < MaxRewrites
    /\ jsonlEpoch' = jsonlEpoch + 1 /\ rewritesDone' = rewritesDone + 1
    /\ bCorrupt' = (bCorrupt \/ bState = "scanning")
    /\ nHotTailOnly' = FALSE /\ nIdxGen' = 0 /\ nOpenFdGen' = 0 /\ nHotTailStart' = 1
    /\ LET intact == ~nHotTailOnly \/ (nOpenFdGen = nIdxGen /\ nOpenFdGen # 0)
                     \/ (nOpenFdGen = 0 /\ diskIdxGen = nIdxGen /\ diskIdxGen # 0)
           mat == IF intact THEN (1 .. (nHotTailStart - 1)) \cup nInMemEntries
                  ELSE IF VerifyHeaderOnReopen THEN (1 .. jsonlLen) \cup nInMemEntries
                  ELSE nInMemEntries
       IN /\ nInMemEntries' = mat /\ nLostPreTail' = (nLostPreTail \/ ~(1 .. jsonlLen \subseteq mat))
    /\ UNCHANGED <<jsonlLen, partialWrite, nextIdxGen, diskIdxGen, inodes,
                   bState, bSnapLen, bSnapEpoch, bSnapPartial, bTargetSession,
                   tuiActiveSession, tuiKnownIdxSession, nState>>

Next ==
    \/ JsonlBeginPartialAppend \/ JsonlFinishAppend \/ ExternalJsonlRewrite
    \/ BuilderStart \/ BuilderFinishScan \/ BuilderCommit
    \/ DiskIdxInPlaceOverwrite \/ DiskIdxDeleted \/ TuiSwitchSession
    \/ NodeOpen \/ NodeIdleCloseIdxFd \/ NodeColdLookup \/ NodeWriteToFile

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ jsonlLen \in 2..MaxEntries /\ jsonlEpoch \in 1..(MaxRewrites + 1)
    /\ partialWrite \in BOOLEAN /\ rewritesDone \in 0..MaxRewrites
    /\ nextIdxGen \in 2..(MaxIdxGen + 1) /\ diskIdxGen \in 0..MaxIdxGen
    /\ bState \in {"idle", "scanning", "ready"} /\ bTargetSession \in Sessions
    /\ tuiActiveSession \in Sessions /\ tuiKnownIdxSession \in Sessions
    /\ nState \in {"unopened", "open"} /\ nHotTailOnly \in BOOLEAN
    /\ nIdxGen \in 0..MaxIdxGen /\ nOpenFdGen \in 0..MaxIdxGen /\ nLostPreTail \in BOOLEAN

NoSilentPreTailLoss == ~nLostPreTail
NoCorruptPublishedIndex ==
    diskIdxGen # 0 => (~inodes[diskIdxGen].corrupt /\ ~inodes[diskIdxGen].partialMidLine)
NoCrossSessionIdxOverwrite == tuiKnownIdxSession = tuiActiveSession
=================================================================
