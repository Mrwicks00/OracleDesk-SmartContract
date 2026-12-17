---------------------------- MODULE resolver ----------------------------
(***************************************************************************)
(* Resolution lifecycle of one market: the resolver contract's            *)
(* `ResolutionState`, its signer-mode attestations/proposal, price mode,  *)
(* the guardian, expiry, and market-core's `MarketStatus`.                *)
(*                                                                         *)
(* #344: the guardian is an actor distinct from the admin, snapshotted per *)
(* market at reveal, and on large markets (sets_minted >= veto threshold)  *)
(* its acts are scheduled (`pendingAct`), vetoable, and executed only     *)
(* after `Delay` with their reason re-checked.                            *)
(*                                                                         *)
(* Source of truth: contracts/resolver/src/lib.rs (record_attestation,    *)
(* cancel_proposal, finalize_signers, guardian_void_market, resolve_price,*)
(* expire_market, propose/accept_guardian, execute_guardian_act,          *)
(* veto_guardian_act) and contracts/market-core/src/lib.rs (resolve,      *)
(* void_market). See docs/formal/README.md for the abstraction.           *)
(*                                                                         *)
(* Soroban reverts an invocation atomically on any error, so an error is  *)
(* modelled as the action not being enabled. The order of the guards      *)
(* therefore only matters for *which* error the contract reports.         *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
    Signers,        \* the configured signer set (resolver SignerConfig.signers)
    T,              \* attestation threshold
    C,              \* market close_time
    W,              \* dispute_window
    RG, OG, SG,     \* REVEAL / ORACLE / SIGNER grace after close_time
    D,              \* resolution deadline (close_time + RESOLUTION_GRACE_SECS)
    MaxCancels,     \* MAX_CANCELS_PER_MARKET
    AllowPrice,     \* BOOLEAN: price mode (and a flapping oracle) is reachable
    AllowGuardian,  \* BOOLEAN: the guardian may cancel a proposal / void
    AllowExpire,    \* BOOLEAN: anyone may call expire_market
    AllowBypass,    \* BOOLEAN: the market-core admin swaps in another resolver
    Honest,         \* signers that (under fairness) attest "Yes" when they can
    Guardians,      \* identities that can hold the guardian role (#344)
    AllowVeto,      \* BOOLEAN: a VetoConfig is set (large-market acts are delayed)
    Delay           \* VetoConfig.delay_secs in ticks (<= MAX_GUARDIAN_DELAY)

ASSUME /\ T \in 1..Cardinality(Signers)
       /\ C \in Nat /\ W \in Nat /\ MaxCancels \in Nat
       /\ D >= C + RG /\ D >= C + OG /\ D >= C + SG
       /\ Honest \subseteq Signers
       /\ Guardians /= {} /\ "admin" \notin Guardians
       /\ Delay \in Nat /\ Delay >= 1

Outcomes == {"Yes", "No", "Invalid"}
Terminal == {"Finalized", "Expired"}   \* ResolutionState::is_terminal()
Min(a, b) == IF a < b THEN a ELSE b
Perm == Permutations(Signers)
Reasons == {"DisputeUpheld", "SignersStalled", "UnrevealedSpec",
            "OracleUnavailable"}
\* Who can sign a guardian entrypoint: any guardian identity, or the admin.
Actors == Guardians \cup {"admin"}

(* `now` saturates at D: every guard compares it with a threshold <= D, so  *)
(* later time is indistinguishable. A proposal stores its `age` in ticks,  *)
(* saturating at W, instead of `proposed_at` (now < at + W  <=>  age < W). *)
VARIABLES
    now, status, mode, state, attested, proposal, cancels, oracleUp,
    \* history (auditing only, never read by an action's enabling condition)
    propSeq, cancelled, resolvedBy, resolvedAfterClose, finalSeq, exits,
    \* #344: the global guardian, the market's snapshot of it (taken at
    \* reveal), whether the market is at or above the veto threshold, the
    \* scheduled guardian act, and (history) who last acted as guardian
    guardian, marketGuardian, large, pendingAct, lastActor

guardVars == << guardian, marketGuardian, large, pendingAct, lastActor >>

vars == << now, status, mode, state, attested, proposal, cancels, oracleUp,
           propSeq, cancelled, resolvedBy, resolvedAfterClose, finalSeq,
           exits, guardian, marketGuardian, large, pendingAct, lastActor >>

NoProp == [outcome |-> "none", age |-> 0, seq |-> 0]
HasProp == proposal.outcome /= "none"
Count(o) == Cardinality(attested[o])
Quorum(o) == Count(o) >= T

\* #344: a scheduled guardian act. `seq` pins a cancel or DisputeUpheld void
\* to the proposal it was decided against; `age` counts ticks since it was
\* scheduled, saturating at Delay.
NoAct == [kind |-> "none", reason |-> "none", seq |-> 0, age |-> 0]
Pending == pendingAct.kind /= "none"
\* resolver.market_guardian: the reveal-time snapshot, else the global one.
ActingGuardian == IF marketGuardian = "none" THEN guardian ELSE marketGuardian
\* A VetoConfig is set and the market is at or above its threshold.
Delayed == AllowVeto /\ large

Init ==
    /\ now = 0
    /\ status = "Open"
    /\ mode = "none"
    /\ state = "Unconfigured"
    /\ attested = [o \in Outcomes |-> {}]
    /\ proposal = NoProp
    /\ cancels = 0
    /\ oracleUp = TRUE
    /\ propSeq = 0
    /\ cancelled = {}
    /\ resolvedBy = "none"
    /\ resolvedAfterClose = FALSE
    /\ finalSeq = 0
    /\ exits = 0
    /\ guardian \in Guardians
    /\ marketGuardian = "none"
    /\ large \in IF AllowVeto THEN BOOLEAN ELSE {FALSE}
    /\ pendingAct = NoAct
    /\ lastActor = "none"

(* market-core status leaves Open exactly once. `resolve` needs now >= C;  *)
(* `void_market` has no time guard but is only ever called with one.       *)
Leave(newStatus, by) ==
    /\ status = "Open"
    /\ status' = newStatus
    /\ resolvedBy' = by
    /\ resolvedAfterClose' = (now >= C)
    /\ exits' = exits + 1

\* resolver.register_signer_spec: assert_unconfigured, then SignersPending.
RegisterSigners ==
    /\ state \notin Terminal
    /\ mode = "none"
    /\ mode' = "signers"
    /\ state' = "SignersPending"
    /\ marketGuardian' = guardian          \* #344: snapshot at reveal
    /\ UNCHANGED << now, status, attested, proposal, cancels, oracleUp,
                    propSeq, cancelled, resolvedBy, resolvedAfterClose,
                    finalSeq, exits, guardian, large, pendingAct, lastActor >>

\* resolver.register_price_spec: state stays Unconfigured in price mode.
RegisterPrice ==
    /\ AllowPrice
    /\ state \notin Terminal
    /\ mode = "none"
    /\ mode' = "price"
    /\ marketGuardian' = guardian          \* #344: snapshot at reveal
    /\ UNCHANGED << now, status, state, attested, proposal, cancels, oracleUp,
                    propSeq, cancelled, resolvedBy, resolvedAfterClose,
                    finalSeq, exits, guardian, large, pendingAct, lastActor >>

\* resolver.attest: dedup per (outcome, signer); first quorum proposes; an
\* Invalid quorum displaces a pending Yes/No proposal (and restarts its
\* window); a pending Invalid is never displaced.
Attest(s, o) ==
    /\ mode = "signers"
    /\ state \notin Terminal
    /\ now >= C
    /\ s \notin attested[o]
    /\ (s \in Honest => o = "Yes")      \* honest signers only ever vote Yes
    /\ attested' = [attested EXCEPT ![o] = @ \cup {s}]
    /\ LET quorum == Cardinality(attested[o]) + 1 >= T
           may    == ~HasProp
                     \/ (o = "Invalid" /\ proposal.outcome /= "Invalid")
       IN IF quorum /\ may
          THEN /\ proposal' = [outcome |-> o, age |-> 0, seq |-> propSeq + 1]
               /\ propSeq' = propSeq + 1
          ELSE UNCHANGED << proposal, propSeq >>
    /\ UNCHANGED << now, status, mode, state, cancels, oracleUp, cancelled,
                    resolvedBy, resolvedAfterClose, finalSeq, exits >>
    /\ UNCHANGED guardVars

\* The preconditions of cancel_proposal(DisputeUpheld): inside the window,
\* rate limited. The contract does not look at ResolutionState here, and
\* neither does this.
CancelPre ==
    /\ mode = "signers"
    /\ HasProp
    /\ proposal.age < W
    /\ cancels < MaxCancels

\* Removes only the proposal; attestations and counts stay.
DoCancel ==
    /\ proposal' = NoProp
    /\ cancels' = cancels + 1
    /\ cancelled' = cancelled \cup {proposal.seq}

\* resolver.cancel_proposal, immediate path: signed by the market's guardian
\* (never the admin, #344), no act pending, market below the veto threshold.
Cancel(who) ==
    /\ AllowGuardian
    /\ who = ActingGuardian
    /\ ~Pending
    /\ ~Delayed
    /\ CancelPre
    /\ DoCancel
    /\ lastActor' = who
    /\ UNCHANGED << now, status, mode, state, attested, oracleUp, propSeq,
                    resolvedBy, resolvedAfterClose, finalSeq, exits,
                    guardian, marketGuardian, large, pendingAct >>

\* resolver.finalize_signers. It does not check ResolutionState itself; a
\* finalized or voided market fails inside market-core (MarketNotOpen).
Finalize ==
    /\ mode = "signers"
    /\ ~Pending                            \* #344: a pending act freezes it
    /\ HasProp
    /\ proposal.age >= W
    /\ Quorum(proposal.outcome)
    /\ Leave(IF proposal.outcome = "Invalid" THEN "Void" ELSE proposal.outcome,
             "signers")
    /\ state' = "Finalized"
    /\ finalSeq' = proposal.seq
    /\ UNCHANGED << now, mode, attested, proposal, cancels, oracleUp, propSeq,
                    cancelled >>
    /\ UNCHANGED guardVars

\* Each GuardianReason's on-chain check in guardian_void_market.
VoidReason(r) ==
    CASE r = "DisputeUpheld"     -> mode = "signers" /\ HasProp /\ proposal.age < W
      [] r = "SignersStalled"    -> mode = "signers" /\ ~HasProp /\ now >= C + SG
      [] r = "UnrevealedSpec"    -> mode = "none" /\ now >= C + RG
      [] r = "OracleUnavailable" -> mode = "price" /\ now >= C + OG /\ ~oracleUp

\* resolver.guardian_void_market, immediate path (see Cancel(who)).
GuardianVoid(who, r) ==
    /\ AllowGuardian
    /\ who = ActingGuardian
    /\ state \notin Terminal
    /\ ~Pending
    /\ ~Delayed
    /\ VoidReason(r)
    /\ Leave("Void", "guardian")
    /\ state' = "Finalized"
    /\ lastActor' = who
    /\ UNCHANGED << now, mode, attested, proposal, cancels, oracleUp, propSeq,
                    cancelled, finalSeq, guardian, marketGuardian, large,
                    pendingAct >>

\* #344: the same entrypoints on a market at or above the veto threshold:
\* after authentication and every reason check, the act is stored instead
\* of performed (GuardianActScheduled). Nothing else changes; in
\* particular a dispute bond is not refunded here.
ScheduleAct(who, k, r) ==
    /\ AllowGuardian
    /\ who = ActingGuardian
    /\ ~Pending
    /\ Delayed
    /\ \/ /\ k = "cancel" /\ r = "DisputeUpheld" /\ CancelPre
       \/ /\ k = "void" /\ state \notin Terminal /\ VoidReason(r)
    /\ pendingAct' = [kind   |-> k,
                      reason |-> r,
                      seq    |-> IF r = "DisputeUpheld" THEN proposal.seq ELSE 0,
                      age    |-> 0]
    /\ lastActor' = who
    /\ UNCHANGED << now, status, mode, state, attested, proposal, cancels,
                    oracleUp, propSeq, cancelled, resolvedBy,
                    resolvedAfterClose, finalSeq, exits, guardian,
                    marketGuardian, large >>

\* #344: the veto committee reaches its threshold (veto_guardian_act): the
\* pending act is deleted without effect.
VetoAct ==
    /\ AllowVeto
    /\ Pending
    /\ pendingAct' = NoAct
    /\ UNCHANGED << now, status, mode, state, attested, proposal, cancels,
                    oracleUp, propSeq, cancelled, resolvedBy,
                    resolvedAfterClose, finalSeq, exits, guardian,
                    marketGuardian, large, lastActor >>

\* execute_guardian_act re-checks the act. The dispute window was judged at
\* scheduling, so a cancel or DisputeUpheld void only needs the same
\* proposal (`seq`) still pending; grace periods are judged now.
CancelStillHolds ==
    /\ mode = "signers"
    /\ HasProp
    /\ proposal.seq = pendingAct.seq
    /\ cancels < MaxCancels

VoidStillHolds ==
    /\ state \notin Terminal
    /\ IF pendingAct.reason = "DisputeUpheld"
       THEN mode = "signers" /\ HasProp /\ proposal.seq = pendingAct.seq
       ELSE VoidReason(pendingAct.reason)

ExecCancel ==
    /\ pendingAct.kind = "cancel"
    /\ IF CancelStillHolds
       THEN DoCancel
       ELSE UNCHANGED << proposal, cancels, cancelled >>
    /\ UNCHANGED << status, state, resolvedBy, resolvedAfterClose, exits >>

ExecVoid ==
    /\ pendingAct.kind = "void"
    /\ IF VoidStillHolds
       THEN /\ Leave("Void", "guardian")
            /\ state' = "Finalized"
       ELSE UNCHANGED << status, state, resolvedBy, resolvedAfterClose, exits >>
    /\ UNCHANGED << proposal, cancels, cancelled >>

\* #344: execute_guardian_act, permissionless once the delay has passed. The
\* act either takes effect or is dropped (GuardianActDropped); either way it
\* no longer freezes the market.
ExecuteAct ==
    /\ Pending
    /\ pendingAct.age >= Delay
    /\ ExecCancel \/ ExecVoid
    /\ pendingAct' = NoAct
    /\ UNCHANGED << now, mode, attested, oracleUp, propSeq, finalSeq,
                    guardian, marketGuardian, large, lastActor >>

\* #344: propose_guardian (admin) + accept_guardian (the new guardian). Only
\* the global role moves; a market that snapshotted its guardian keeps it.
RotateGuardian ==
    /\ AllowGuardian
    /\ \E g \in Guardians \ {guardian} : guardian' = g
    /\ UNCHANGED << now, status, mode, state, attested, proposal, cancels,
                    oracleUp, propSeq, cancelled, resolvedBy,
                    resolvedAfterClose, finalSeq, exits, marketGuardian, large,
                    pendingAct, lastActor >>

\* #344: trading moves open interest across the veto threshold. Only before
\* close; afterwards sets_minted no longer changes in this model.
OIChange ==
    /\ AllowVeto
    /\ now < C
    /\ status = "Open"
    /\ large' = ~large
    /\ UNCHANGED << now, status, mode, state, attested, proposal, cancels,
                    oracleUp, propSeq, cancelled, resolvedBy,
                    resolvedAfterClose, finalSeq, exits, guardian,
                    marketGuardian, pendingAct, lastActor >>

\* resolver.resolve_price: oracle outcome is environment non-determinism.
ResolvePrice(o) ==
    /\ mode = "price"
    /\ now >= C
    /\ state \notin Terminal
    /\ oracleUp
    /\ Leave(o, "price")
    /\ state' = "Finalized"
    /\ UNCHANGED << now, mode, attested, proposal, cancels, oracleUp, propSeq,
                    cancelled, finalSeq >>
    /\ UNCHANGED guardVars

\* The oracle feed becoming usable/unusable (staleness, history ageing out).
OracleFlip ==
    /\ AllowPrice
    /\ oracleUp' = ~oracleUp
    /\ UNCHANGED << now, status, mode, state, attested, proposal, cancels,
                    propSeq, cancelled, resolvedBy, resolvedAfterClose,
                    finalSeq, exits >>
    /\ UNCHANGED guardVars

\* resolver.expire_market: after the deadline, settles from a usable price,
\* refuses while a quorum-backed proposal exists, otherwise voids.
Expire ==
    /\ AllowExpire
    /\ state \notin Terminal
    /\ now >= D
    /\ ~(mode = "signers" /\ HasProp /\ Quorum(proposal.outcome))
    /\ \/ /\ mode = "price" /\ oracleUp
          /\ \E o \in {"Yes", "No"} : Leave(o, "price")
          /\ state' = "Finalized"
       \/ /\ ~(mode = "price" /\ oracleUp)
          /\ Leave("Void", "expire")
          /\ state' = "Expired"
    /\ UNCHANGED << now, mode, attested, proposal, cancels, oracleUp, propSeq,
                    cancelled, finalSeq >>
    /\ UNCHANGED guardVars

Tick ==
    /\ \/ now < D
       \/ (HasProp /\ proposal.age < W)
       \/ (Pending /\ pendingAct.age < Delay)
    /\ now' = Min(now + 1, D)
    /\ proposal' = IF HasProp
                   THEN [proposal EXCEPT !.age = Min(@ + 1, W)]
                   ELSE proposal
    /\ pendingAct' = IF Pending
                     THEN [pendingAct EXCEPT !.age = Min(@ + 1, Delay)]
                     ELSE pendingAct
    /\ UNCHANGED << status, mode, state, attested, cancels, oracleUp, propSeq,
                    cancelled, resolvedBy, resolvedAfterClose, finalSeq,
                    exits, guardian, marketGuardian, large, lastActor >>

Next ==
    \/ RegisterSigners
    \/ RegisterPrice
    \/ \E s \in Signers, o \in Outcomes : Attest(s, o)
    \/ \E who \in Actors : Cancel(who)
    \/ Finalize
    \/ \E who \in Actors, r \in Reasons : GuardianVoid(who, r)
    \/ \E who \in Actors, k \in {"cancel", "void"}, r \in Reasons :
          ScheduleAct(who, k, r)
    \/ VetoAct
    \/ ExecuteAct
    \/ RotateGuardian
    \/ OIChange
    \/ \E o \in {"Yes", "No"} : ResolvePrice(o)
    \/ OracleFlip
    \/ Expire
    \/ Tick

Spec == Init /\ [][Next]_vars

(* Liveness assumptions: time passes, the market is configured, honest      *)
(* signers vote Yes when they can, and a ready proposal is finalized.       *)
LiveSpec ==
    /\ Spec
    /\ WF_vars(Tick)
    /\ WF_vars(RegisterSigners)
    /\ WF_vars(Finalize)
    /\ \A s \in Honest : WF_vars(Attest(s, "Yes"))

(***************************************************************************)
(* Properties                                                              *)
(***************************************************************************)
TypeOK ==
    /\ now \in 0..D
    /\ status \in {"Open", "Yes", "No", "Void"}
    /\ mode \in {"none", "price", "signers"}
    /\ state \in {"Unconfigured", "SignersPending"} \cup Terminal
    /\ attested \in [Outcomes -> SUBSET Signers]
    /\ proposal.outcome \in Outcomes \cup {"none"}
    /\ cancels \in 0..MaxCancels
    /\ exits \in 0..1
    /\ guardian \in Guardians
    /\ marketGuardian \in Guardians \cup {"none"}
    /\ large \in BOOLEAN
    /\ pendingAct.kind \in {"none", "cancel", "void"}
    /\ pendingAct.age \in 0..Delay
    /\ lastActor \in Actors \cup {"none"}

\* AtMostOnceFinal: market-core leaves Open at most once ...
AtMostOnceFinal == exits <= 1
\* ... and never changes afterwards (also: a Void market is never Resolved).
StatusMonotone == [][status /= "Open" => status' = status]_vars
VoidMeansNoResolve == [][status = "Void" => status' = "Void"]_vars

\* The resolver reports a terminal state only for a non-Open market.
FinalImpliesClosed == state \in Terminal => status /= "Open"

\* Any Yes/No result of a signer-mode market had threshold support (counts
\* only ever grow). Fails only through the AdminBypass trust assumption.
ResolvedOutcomeHadThreshold ==
    (mode = "signers" /\ status \in {"Yes", "No"}) => Quorum(status)

\* A cancelled proposal is never the one finalized: finalization consumes a
\* proposal created after (and distinct from) every cancelled one.
NoFinalizeAfterCancelWithoutNewProposal ==
    resolvedBy = "signers" => finalSeq \notin cancelled

\* No resolution or void of any kind before close_time, except admin bypass.
NoResolveBeforeClose ==
    (status /= "Open" /\ resolvedBy /= "bypass") => resolvedAfterClose


\* Signer finalization only happens once the proposal's dispute window elapsed.
WindowRespected ==
    [][(status = "Open" /\ resolvedBy' = "signers") => proposal.age >= W]_vars

\* A pending proposal is never replaced by a later attestation, except by an
\* Invalid quorum (the claimed "re-proposal resets proposed_at" griefing).
ProposalTimestampStable ==
    [][(HasProp /\ proposal'.outcome \in Outcomes /\ proposal'.outcome /= "Invalid")
       => proposal'.seq = proposal.seq]_vars

\* Witness property (expected to be violated): an Invalid quorum displaces a
\* pending Yes/No proposal. Intended behaviour; see README.
NoInvalidDisplacement ==
    [][~(proposal.outcome \in {"Yes", "No"} /\ proposal'.outcome = "Invalid")]_vars

\* Witness property (expected to be violated by resolver_cancel.cfg): a
\* quorum exists for an outcome but no proposal does, so finalize_signers
\* fails with NoProposal although the signers "agreed".
NoStrandedQuorum ==
    ~(mode = "signers" /\ state = "SignersPending" /\ ~HasProp
      /\ \E o \in Outcomes : Quorum(o))

\* #344: the admin never acts as guardian (the guardian is a separate role
\* and the admin fallback exists only for pre-#344 state, not modelled).
AdminNeverActsAsGuardian == lastActor /= "admin"

\* #344: a market's guardian snapshot, once taken at reveal, never changes.
MarketGuardianStable ==
    [][marketGuardian /= "none" => marketGuardian' = marketGuardian]_vars

\* #344: on a market at or above the veto threshold, a guardian void takes
\* effect only by executing an act that was scheduled at least Delay ago
\* (and was not vetoed, since a vetoed act is gone).
NoLargeVoidWithoutDelay ==
    [][(Delayed /\ status = "Open" /\ status' = "Void"
        /\ resolvedBy' = "guardian")
       => (pendingAct.kind = "void" /\ pendingAct.age >= Delay)]_vars

\* #344: the same for proposal cancellations.
NoLargeCancelWithoutDelay ==
    [][(Delayed /\ cancels' > cancels)
       => (pendingAct.kind = "cancel" /\ pendingAct.age >= Delay)]_vars

\* #344: a pending guardian act freezes signer finalization.
PendingActFreezesFinalize ==
    [][(Pending /\ status = "Open") => resolvedBy' /= "signers"]_vars

\* Liveness: honest signers attesting Yes lead to a Resolved market.
Liveness == <>(status \in {"Yes", "No"})

=========================================================================
