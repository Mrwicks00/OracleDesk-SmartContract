# Architecture

See the top-level diagram in [README.md](../README.md#architecture) for the
system at a glance. This doc goes one level deeper into each contract's
responsibilities and the invariants that hold across them.

## Contracts

### market-core

The hub: every binary market lives here as one entry in persistent storage,
keyed by `market_id`. Pricing is a Gnosis-style constant-product FPMM over
internal YES/NO share accounting — no external LP token, no AMM pool
contract per market. `contracts/market-core/src/math.rs` is the entire
pricing engine, pure integer arithmetic, no `Env` dependency, so it's
natively unit-testable and mirrored line-for-line in
[`model/fpmm_model.py`](../model/fpmm_model.py) and
`agents/core/fpmm.ts` for property testing and off-chain quoting.

**Split and merge (complete-set primitives).** Two pool-free entrypoints
convert between collateral and complete sets, modelled on Gnosis's
Conditional Tokens `splitPosition` / `mergePositions`:

- `split(holder, market_id, amount)` pulls `amount` collateral from `holder`
  and credits `amount` YES **and** `amount` NO to `holder`'s `Position`.
  Requires `MarketStatus::Open` and `now < close_time` (reuses
  `assert_tradable`) plus `assert_not_paused`; after close, splitting has no
  purpose and would open timing games.
- `merge(holder, market_id, amount)` debits `amount` YES and `amount` NO
  (rejecting with `InsufficientShares` if either leg is short) and pays
  `amount` collateral back to `holder`. Requires `MarketStatus::Open` but is
  **allowed after `close_time` and while paused**: merging is a pure exit
  that cannot harm the pool, and letting holders de-risk while the resolver
  is slow is valuable. This asymmetry with `split` is deliberate.

Neither touches `reserve_yes`, `reserve_no` or `fees_accrued`, and neither
charges a fee. Both emit `SetsSplit` / `SetsMerged` (`market_id`, `holder`
as topics, `amount` as data) so indexers can track positions. `split`
performs its state writes before the token transfer, matching `buy`.
`math::merge_max(yes, no) = min(yes, no)` (mirrored in the Python model and
the TS agent core) backs the `quote_merge_max(market_id, holder)` view for
frontends offering "merge all".

The TS mirror lives in `agents/core/fpmm.ts` as `mergeMax(yes, no)` and must
stay syntactically valid and in lockstep with `math::merge_max`; the agents
test suite exercises known values against the Rust and Python implementations.

**Invariant proof for split/merge.** Let `S = sets_minted`,
`R_y, R_n` be the reserves and `Σpos.yes, Σpos.no` the summed holder legs.

- *Split* adds `amount` to `S`, to `Σpos.yes` and to `Σpos.no`, so
  `R_y + Σpos.yes == S` (and the NO twin) is preserved. The collateral
  balance grows by exactly `amount`, so `balance == S + fees_accrued +
  lp_fees` holds.
- *Merge* subtracts `amount` from `S` and from both sums, and pays out
  `amount` collateral; the same two equalities are preserved.
- *Settlement.* Resolved(Yes) pays `R_y + Σpos.yes = S`. Void pays
  `Σ floor((y_i + n_i)/2) + floor((R_y + R_n)/2) <= (Σ(y_i + n_i) + R_y +
  R_n)/2 = S`. Split can increase the number of holders each losing up to
  0.5 unit to flooring, but the total is bounded by `S` — the
  `void_total_payout_never_exceeds_sets_with_split` test asserts this.

**MAX_SETS griefing (split).** `split` is bounded by `math::MAX_SETS`
(`MarketTooLarge` above it), the same cap `buy` enforces. An attacker can
therefore split up to `MAX_SETS` and block further `buy` calls at the cost
of locking that much capital, then merge out risk-free. Decision: keep the
shared cap rather than add a separate per-market split cap or exclude split
sets from the `buy` limit. A separate cap would let `sets_minted` exceed
`MAX_SETS` (breaking the settlement bound above), and excluding split sets
from the `buy` limit would let `sets_minted` grow unbounded. The griefing
cost is locking the full `MAX_SETS` of collateral, which is expensive and
recoverable only by the attacker's own merge; the alternative designs are
worse. This is documented as a known limitation.

**Pause semantics for merge.** Because `merge` works while paused, a paused
contract can still pay out collateral. This is intentional (a pure exit
cannot harm the pool) and is recorded in `SECURITY.md`.

**`sell` accounting.** `sell` now uses `checked_sub` for `sets_minted`
(previously an unchecked `-=`), so a bug can never drive `S` negative and
break the settlement bound.

**Solvency invariant** (holds after every state transition — see the test
suite for the ones exercised): the contract's own SEP-41 token balance for a
market equals `sets_minted + fees_accrued + lp_fees` (`fees_accrued` is the
protocol's pending share of trading fees, `lp_fees` the creator's — see the
fee split below), and `reserve_yes + Σ(user yes positions) == sets_minted`
(symmetrically for `no`).

**Fee split and recipient snapshot.** `create_market` snapshots a
`FeeTerms { recipient, protocol_share_bps }` side entry per market, so
`propose_treasury` / `set_protocol_fee_share_bps` only affect markets created
after them. Each trade's fee is split once at accrual time
(`math::split_fee`, protocol shares round up so `protocol + lp == fee`
exactly): the protocol portion accumulates in `Market.fees_accrued` and is
swept to the snapshotted recipient by the permissionless `sweep_fees`
(old `FeesSwept` event kept for indexers, plus `FeesSweptTo`); the creator
portion accumulates in a `LpFees(market_id)` side entry, claimable any time
(before finality too) via `claim_lp_fees`, and also drained by
`claim_pool_remainder`. Markets created before this change have no
`FeeTerms` entry and fall back to the old behavior: recipient = whatever
`DataKey::Treasury` holds at sweep time, `protocol_share_bps = 10_000` —
fully backward compatible, no migration transaction needed. The separate
LP balance (rather than adding fees to the reserves) is deliberate: it does
not move `k` or the price and maps directly onto the per-LP fee accumulator
of the future multi-LP design ([wave-issue 02](wave-issues/02-multi-lp-liquidity.md)).

**Trade bounds and circuit breakers.** Two layers of protection beyond the
share-count slippage parameters:

- *Deadline + limit price* (#12): `buy_v2` / `sell_v2` take a
  `deadline` (ledger **timestamp**, unix seconds) checked before anything
  else, and a `limit_price_bps` bounding the **average execution price**
  (`collateral_in / shares_out` for buys, `collateral_out / shares_in` for
  sells, fee included, compared by cross-multiplication). `0` means "no
  limit" for buys; for sells it is trivially satisfied and buys no
  protection. The original `buy` / `sell` remain as thin wrappers for
  backward compatibility (same body, no bounds).
- *Per-market breakers* (#10): `BreakerConfig { max_impact_bps, band_bps }`
  is snapshotted per market from an admin default (`set_default_breaker`,
  which rejects `band_bps < max_impact_bps` because that makes one trade
  cover the whole band). `max_impact_bps` bounds a single trade's
  |post − pre| YES-price move (`>` — a trade moving exactly the cap
  passes); `band_bps` bounds |post − ledger-open price|, with the reference
  stored in short-TTL **temporary** storage keyed by ledger sequence, so it
  resets by itself every ledger. 0 disables either check; legacy markets
  have no config and are unaffected. Breaker trips revert with
  `PriceImpactTooHigh` / `PriceBandExceeded` and — because Soroban rolls
  back an invocation's events on `Err` — emit **no** event (the error codes
  and the `would_trip` / `breaker_config` / `breaker_state` views are the
  observability path; see the comment on `check_breakers`).

  *Worst-case lock cost.* The band cannot be ratcheted: the reference is
  the ledger-open price, so an attacker who pushes the price to the band
  edge only blocks further trades for the rest of that ledger (~5 s) —
  and pays the trading fee plus price impact to do it, which arbitrageurs
  can take back the next ledger. The breakers cannot lock a market across
  ledgers by construction.

**Transferability.** `transfer_position(from, to, market_id, outcome,
amount)` moves shares between any two addresses (owner auth; allowed while
`Paused` — a transfer moves no collateral — and after finality until
close-out), rejecting self-transfers, transfers to the contract's own
address (they could never be redeemed) and over-transfers, and emitting
`PositionTransferred` so indexers stay in sync. `transfer_lp(market_id,
new_creator)` (current-creator auth, until `lp_claimed`) moves the single
LP role — the right to `claim_pool_remainder` and `claim_lp_fees` — and
emits `LpTransferred`. Both preserve the solvency invariant by
construction; the position mapping is unchanged down to the "remove
zero entries" rule.

**Runtime enforcement.** The invariant is no longer just a test
property. Every collateral movement in market-core goes through a
checked transfer helper that measures the actual balance delta, and a
global locked-collateral counter is updated on every inflow and outflow.
Every market shares one token balance held at the market-core address, so
the contract no longer trusts that every `token.transfer` moved exactly
the requested amount.

#### Runtime solvency accounting

**Economics.** LP worst-case loss, the rounding argument and the no-arbitrage
theorem for this exact integer math are in [fpmm-economics.md](fpmm-economics.md)
(executable checks: `model/fpmm_bounds.py`).

**Resolution commitment**: `resolution_hash` is fixed at `create_market`
time — see [ADR 0001](adr/0001-resolution-commitment.md) for why.

Lifecycle: `create_market` → `buy`/`sell` (while open; `buy_v2`/`sell_v2`
with bounds) → `resolve` or `void_market` (resolver-only) → `redeem` per
holder, `claim_pool_remainder` for the creator/LP, `sweep_fees`
(permissionless) to the snapshotted fee recipient. Positions and LP
ownership can change hands at any point via `transfer_position` /
`transfer_lp`. While open, `split`/`merge` convert between collateral and
complete sets without touching the pool (`split` before `close_time`,
`merge` any time before resolution, including while paused). After
finality, `redeem` handles both legs; `merge` is not used post-resolution.
`finalize_market` (permissionless, after the redemption deadline) closes the
market and sweeps the residual. `get_market_view` exposes an additive
`Lifecycle` (`Open`, `Final`, `Closed`) without changing the stored `Market`
XDR; `get_position` returns zero for `Closed`, and closed transfers fail with
`MarketClosedOut`. Dead position entries may be removed permissionlessly with
`purge_closed_positions`.

A per-market `SettleState` side entry (views `settle_state` and
`redeem_deadline`) tracks user-held outstanding shares, the finality
timestamp, a per-market redemption horizon snapshotted at creation (default
365 days; admin-set default bounded to 180–1825 days), what has already been
paid out, and whether the market is closed. `redeem` and
`claim_pool_remainder` maintain it on every payout. Once
`finalized_at + horizon_secs` has passed, anyone can call `finalize_market`:
it reserves exactly what the outstanding shares can still claim
(`settle_upper` — for void markets the aggregate floor, which is at least
the sum of the per-holder floors) plus any unclaimed LP remainder, then
sweeps the market's **entire** remaining balance — expired user claims,
void rounding dust, the unclaimed remainder and accrued fees — to the
treasury, marks the market `RedemptionClosed`, and zeroes the market's
balance. A holder who redeems before the deadline is paid the exact
`settle_value` they would have received without finalization; expired claims
go to the treasury rather than the LP, so the LP cannot profit from
suppressing redemptions. Markets created before this bookkeeping existed
have no `Settle` entry: they have no deadline and cannot be finalized
(`NotSupported`), and stay redeemable through the old paths.

A per-market **TWAP accumulator** records a time-weighted price. Every trade
(`buy`/`sell`) folds the market's pre-trade price into a cumulative
`price × time` value before reserves move (Uniswap-v2 semantics), with state
in `Oracle(id)` and a 16-slot ring of `Obs(id, k)` observations so the
`Market` entry's XDR is unchanged. `observe(id, seconds_ago)`,
`twap(id, window_secs)` and `price_cumulative(id)` read it back: between two
bracketing observations the cumulative is interpolated (exact — the
cumulative is piecewise-linear between trades, since no price moves inside
an interval), past the newest observation the last price
is extended counterfactually, and a time earlier than the oldest surviving
observation fails with `ObservationTooOld`. Same-timestamp trades only
refresh the spot price — nothing is accumulated within one ledger, so a
manipulator cannot move the TWAP without holding the price across a ledger
boundary. Markets created before the accumulator existed return
`NotSupported` from these views.

The contract maintains a global counter and a per-market figure:

-  `DataKey::TotalLocked` (instance, `i128`, initialised to `0` in the
    constructor): the sum over all markets of collateral the contract
    still owes (unredeemed claims plus unswept fees).
-  `DataKey::Locked(market_id)` (persistent, `ii128`, same TT\ policy as
    `Market`): the per-market share of that obligation. It is kept in a
    separate entry so the `Market` XDR layout does not change.

Every collateral movement goes through `transfer_in` / `transfer_out`,
which measure the actual balance delta around the transfer:

Independent resolution modes, all ultimately calling
`market_core.resolve(market_id, outcome)`:

- **PriceThreshold**: reads a [Reflector](https://reflector.network) SEP-40
  price feed at a timestamp aligned to the feed's `resolution()` grid at or
  *before* the market's `close_time` (`close_time - close_time % resolution`),
  walking back along the grid — at most `MAX_LOOKBACK_RECORDS` (12) records,
  and never past `max_staleness` — until it finds a published record. A feed
  with `resolution() == 0` or a non-positive published price is `InvalidPrice`;
  a grid the feed simply has no record on (or one the bounded walkback
  exhausts) is `StalePrice`, so operators should resolve before the window
  closes and guardians may void via the `OracleUnavailable` path after grace.
  The legacy `Price` spec compares the threshold in feed-native units (raw
  integer, no scaling); the decimal-explicit scaled spec
  (`ScaledPriceConfig`) carries
  `threshold_decimals` and rescales both sides to the coarser of
  `decimals()` and `threshold_decimals` before comparing — see ADR 0001,
  "Price threshold units". `preview_price(market_id)` reads the feed's newest
  record (`lastprice`) read-only, without resolving or storing anything.
  Anyone may first pin the grid read with `snapshot_price`; for a scaled
  market the snapshot also pins the feed's `decimals()` (issue #321, see
  "Oracle history retention" below).
- **PriceTwap**: the time-weighted-average price threshold (issue #27,
  `TwapConfig` + `register_twap_spec`/`resolve_twap`). Samples
  `price(asset, ts)` at every `resolution()`-aligned timestamp in
  `(close_time - window, close_time]` — at most `MAX_TWAP_SAMPLES` (32)
  reads — skips missing records, and rejects fewer than `min_samples`
  samples or any gap above `max_gap` (start→first, consecutive, and
  last→close) with `StalePrice`. The average is an integer-only, checked
  `i128` sum weighted by time-to-next-sample (the last sample's weight runs
  through `close_time` inclusive), floored before the threshold comparison,
  and emitted as `TwapResolution` alongside the unchanged
  `PriceResolution`/`V2` pair. It commits through its own domain-tagged
  preimage (ADR 0001, "TWAP resolution variant") and is `WrongMode` for
  `snapshot_price`/`preview_price`, which pin single prints. A market uses
  at most one price shape: `assert_unconfigured` covers
  `Price`/`PriceScaled`/`PriceTwap` together.
- **Attested**: m-of-n signer votes on a resolver-local
  `AttestedOutcome { Yes, No, Invalid }`; once `threshold` signers agree, a
  dispute window opens; anyone can finalize after it elapses, or the
  market's guardian (a role separate from the resolver's `admin` since #344,
  snapshotted at reveal) can `cancel_proposal` during the window.
  Finalizing `Yes`/`No` calls market-core's `resolve`; finalizing `Invalid`
  calls `void_market` (every share redeems at 0.5) and emits
  `CommitteeVoided`, so signers who agree a question is unanswerable no
  longer need the guardian to void it. market-core's `Outcome` is
  unchanged. Each outcome has its own counter and signers are deduplicated
  per `(outcome, signer)`; the first outcome to reach threshold is
  proposed and later `Yes`/`No` quorums never move it, except that an
  `Invalid` quorum replaces a pending `Yes`/`No` proposal and restarts the
  dispute window. `attest` requires `close_time` to have passed, which is
  what keeps a committee void (market-core's `void_market` has no close-time
  guard) from happening early. Proposals and finalizations emit
  `ResolutionProposedV2` / `ResolutionFinalizedV2` (carrying
  `AttestedOutcome`); the old `Outcome`-typed events are no longer
  emitted. Storage keys are versioned (`AttestationV2`, `CountV2`,
  `ProposalV2`); see ADR 0003 for the redeploy runbook and the legacy-key
  fallback.
- **Weighted keys**: a committee of raw Ed25519 public keys with weights.
  Members sign a domain-separated message off-chain and anyone submits the
  signatures to `submit_signatures` in one transaction; the weight threshold
  starts the same dispute window. `cancel_proposal` moves the market to a new
  round, invalidating earlier signatures. Message format: ADR 0001.
- **Committee with time-locked key rotation** (#35): binds resolution to a
  reusable committee registry rather than raw addresses. The admin can propose
  membership and threshold rotations with a mandatory delay (`rotation_delay >= 86_400`).
  Markets commit to `(committee_id, min_epoch, max_rotation_delta, dispute_window)`.
  Votes are checked and recounted against the committee member set snapshotted at
  the epoch in force at the market's `close_time` (#297). `epoch_at` walks back
  from the current epoch through `EpochStart` timestamps to find the epoch whose
  start is ≤ `close_time`, at most `max_rotation_delta + 1` reads. The pin is
  written on the first attestation after close or through the permissionless
  `pin_committee_epoch(market_id)` entrypoint. Rotations after `close_time` have
  no effect on in-flight markets: members rotated out keep their counted votes,
  members rotated in cannot attest, and the threshold from the pinned snapshot
  is used. `max_rotation_delta` is capped at 16 to bound the walk-back footprint.
  Legacy committees without `EpochStart` entries pin to epoch 1 (treated as
  started at creation).
- **Hybrid (price feed with attested fallback)** (#36): commits to a Reflector
  price rule and a fallback signer set. If the oracle feed fails or is unavailable
  after `close_time + fallback_delay`, anyone can call `open_fallback(market_id)` to
  allow fallback signers to propose and attest. If a valid price report arrives before
  the fallback dispute window closes, `resolve_price` immediately supersedes the proposal
  and resolves the market.

-  *Inbound* transfers must increase the contract balance by exactly the
    requested amount. Any mismatch reverts with `Error::CollateralMismatch`.
-  *Outbound* transfers must decrease it by exactly the amount (else
    `CollateralMismatch`), and after the decrement of `TotalLocked` the
    global guard checks `token.balance(contract) >= TotalLocked`.
    Otherwise the call reverts with `Error::Insolvent`.

The accounting rules are exactly:

The resolution lifecycle (both modes, the guardian, expiry and market-core's
status) is model-checked in TLA+; see [formal/README.md](formal/README.md) for
the properties, the findings and the conformance tests that replay the traces.

None of these modes can be configured until the revealed spec's hash matches the
market's commitment (`register_price_spec`, `register_signer_spec`,
`register_committee_spec`, or `register_hybrid_spec` — see ADR 0001).
A guardian can also `guardian_void_market` an unresolvable market directly,
subject to time windows and typed audit reasons.

#### Oracle history retention

SEP-40 oracles, Reflector included, keep a bounded history: records are
published at a fixed cadence (the feed's `resolution()`) and only a fixed
number of recent ones are retained, so `price(asset, timestamp)` returns
`None` once `timestamp` falls outside that window. Look the current values
up from Reflector's documentation or the feed contract itself; do not
assume them. A price market nobody resolves before its `close_time` record
ages out would otherwise return `PriceUnavailable` forever and could only be
voided.

`snapshot_price(market_id, caller)` closes that gap. Anyone may call it
after `close_time` while the market is unresolved; it reads the committed
feed exactly as resolution does (on the `resolution()` grid, at or before
`close_time`), validates it with the same rule
(`validate_price`: not after close, price strictly positive, no older than
`max_staleness`), and
stores it as a `PriceSnapshot`. An invalid read is never stored, and the
first valid snapshot wins (`SnapshotExists`): the answer for a fixed
`(asset, close_time)` is deterministic, so this deliberately prefers
determinism over an oracle later rewriting history. Every price path
(`resolve_price`, `expire_market`, `open_fallback`, and the guardian's
`OracleUnavailable` check) uses a stored snapshot before the live feed and
then skips the oracle call. `PriceResolutionV2` adds `from_snapshot`; the
original `PriceResolution` is still emitted alongside it for one release.

Operators and agents should call `snapshot_price` within one oracle period
of `close_time` (CLI: `stellar contract invoke --id $RESOLVER -- snapshot_price
--market_id <id> --caller <address>`). A late snapshot is still accepted as
long as the oracle has the record.

**Scaled markets (#321).** `snapshot_price` on a `PriceScaled` market stores a
`ScaledSnapshot { data, feed_decimals, taken_at, taken_by }` under its own key:
the grid record and the feed's `decimals()`, read in the same call. Resolution
prefers it (re-validated against `max_staleness`), so neither the record
ageing out nor a later `decimals()` change can alter the rescaled comparison.

**TWAP markets (#321).** A TWAP reads up to 32 grid records spread over
`window` seconds, and the oldest age out first, possibly before close for a
long window. `snapshot_twap_samples(market_id, caller, max_reads)` stores grid
samples one slot at a time in `TwapSamples(market_id)` (a `Map<slot_ts,
TwapSlot>`, at most `MAX_TWAP_SAMPLES` entries):

- Permissionless with caller attribution; at most `min(max_reads, 8)` feed
  reads per call, oldest slot first; already-stored slots are skipped.
- Callable before close for slots whose timestamp has passed: their answer
  is final. "No record" is stored as `Missing` only once
  `slot_ts <= now - resolution`, so a record about to be published is never
  frozen as absent.
- A record is validated as resolution would (`price > 0`, not after
  `close_time`, not newer than its slot query); an invalid one aborts the
  call and is never stored.
- `resolve_twap` (and the guardian's `OracleUnavailable` check) uses stored
  slots first and reads only the missing ones live. Both feed the same
  ordered slot answers to one pure computation (`twap_from_slots`), so any
  split between stored and live slots gives exactly the full-live-read
  outcome. `PriceResolutionSource { from_snapshot, stored_slots, live_slots }`
  reports the split; `TwapResolution` is unchanged.
- The grid period is pinned in `TwapGrid(market_id)` at reveal (or, for
  markets revealed before #321, at the first sample snapshot), so a feed
  changing `resolution()` later cannot move which slots count.

`TwapGrid`, `TwapSamples` and `ScaledSnapshot` use the market's TTL target and
are bumped with the market's other entries.

#### Bonded disputes (`SignersDisputable`)

A `SignersDisputable` spec adds an optimistic challenge to Attested mode.
While a proposal's dispute window is open, anyone can `dispute` it by
escrowing `dispute_bond` of the collateral token in the resolver. That
freezes `finalize_signers`, `attest`, `cancel_proposal` and `expire_market`
(`DisputeActive`) and escalates to the authority committed in the spec: the
guardian (`settle_dispute`) or a `k`-of-`n` committee disjoint from the
signers (`escalation_attest`). Upholding the proposal resolves to it and
forfeits the bond to market-core's treasury; any other ruling resolves to the
verdict (or voids for `Invalid`) and returns the bond. If nobody rules within
`escalation_timeout` of the dispute, anyone may `expire_dispute`: the market is
voided and the bond refunded. `guardian_void_market` during a dispute also
refunds it. Bonds leave escrow only via the permissionless
`claim_dispute_bond` (pull, so a payee that cannot receive cannot block
settlement); the resolver's token balance always equals the bonds it still
holds.

```mermaid
stateDiagram-v2
    [*] --> SignersPending: register_disputable_spec
    SignersPending --> SignersPending: attest (proposal at threshold)
    SignersPending --> Finalized: finalize_signers (window elapsed)
    SignersPending --> Disputed: dispute (window open, bond escrowed)
    Disputed --> Finalized: settle_dispute / escalation_attest (k votes)
    Disputed --> Finalized: expire_dispute (timeout, void, refund)
    Disputed --> Finalized: guardian_void_market (void, refund)
    SignersPending --> Expired: expire_market (no pending proposal)
    Finalized --> [*]: claim_dispute_bond pays the payee
```

**Rewards, honestly:** a winning disputer only gets their bond back. The
resolver holds no funds besides bonds, so there is nothing to pay a reward
from until signers also post bonds (signer staking is separate work). The
incentive to dispute is therefore protecting one's own position, not profit.

Liveness: `resolution_deadline` is `close_time` + 30 days. After it anyone can
call `expire_market`, which resolves the market if it still can be (valid
price feed) and otherwise voids it through market-core, so collateral is never
locked behind a missing reveal or a silent committee. See ADR 0001.

#### Attestation evidence linking (`reasoning-registry`)

Attestation votes can be bound to cryptographic traces recorded in `reasoning-registry`.
When configured via `set_evidence_config(min_policy, registry)`:
- Signers call `attest_with_evidence` citing `(trace_hash, reasoning_hash)`.
- The resolver queries `reasoning-registry` via cross-contract call to confirm that
  the trace has been published and satisfies `EvidencePolicy` (e.g. `RawBytes` vs `ReasoningBounded`).
- Each `trace_hash` can only be cited once per market (`EvidenceUsed` prevents replay).
- An audit trail of cited traces is preserved on-chain (`evidence_count`, `evidence_at`).

#### Constrained guardian powers and audit trail

To limit administrative discretion:
- **Dispute window bounds**: `cancel_proposal` can only be executed while a dispute window
  is actively open (`DisputeWindowClosed` error if closed).
- **Grace periods for voiding**: `guardian_void_market` cannot void arbitrarily; it requires
  `close_time + REVEAL_GRACE_SECS` (3 days) for unrevealed specs, `close_time + ORACLE_GRACE_SECS`
  (1 day) for failing price feeds, and `close_time + SIGNER_GRACE_SECS` (7 days) for unresponsive
  signers (`GracePeriodNotElapsed` error if called early).
- **Rate limiting**: `MAX_CANCELS_PER_MARKET = 2` prevents infinite cancellation griefing.
- **Audit trail**: Every guardian cancellation or void requires a typed `GuardianReason`
  (`StaleOracleFeed`, `CompromisedSigner`, `AmbiguousSpec`, `LivenessFailure`, `Other`),
  and emits a `GuardianAction` event with full contextual metadata.

#### Guardian role, per-market snapshot and committee veto (#344)

The guardian is not the admin. `DataKey::Guardian` holds a `GuardianRef`
(`Address` or `Committee(id)` of the resolver's registry), set by the
constructor's `guardian` argument and changed only by `propose_guardian`
(admin) → `accept_guardian` (the new guardian) within 7 days, or withdrawn by
`cancel_guardian_transfer` (admin). The admin keeps configuration
(`propose_admin`, `set_evidence_config`, `set_veto_config`, wiring) and is
expected to be the timelock (ADR 0008); the guardian can stay fast.

- **Who acts.** Each reveal snapshots the current guardian into
  `MarketGuardian(market_id)` (`market_guardian` view). `cancel_proposal`,
  `guardian_void_market` and `settle_dispute` authenticate that guardian; a
  market with no snapshot (unrevealed, or revealed before #344) uses the
  global guardian, and only a resolver that never had one set falls back to
  the admin. A committee guardian signs through the `_v2` entrypoints, which
  take `signers: Vec<Address>` (distinct current members, at least the
  threshold, each signing).
- **How much one act can do.** With a `VetoConfig { committee_id,
  threshold_sets, delay_secs }` set, a guardian act on a market whose
  `sets_minted >= threshold_sets` is scheduled for `now + delay_secs`
  (`delay_secs <= MAX_GUARDIAN_DELAY`, 2 days) instead of applied. The veto
  committee, pinned at its scheduling epoch, can delete it by threshold
  (`veto_guardian_act`). After `eta` anyone calls `execute_guardian_act`,
  which re-checks the reason and the targeted proposal and either performs
  the act or drops it. `guardian_options_v2` marks each reason `delayed` when
  it would be scheduled, and `pending_guardian_act` exposes a pending act.
- **Windows stay meaningful.** A pending act freezes `finalize_signers`
  (`DisputeWindowOpen`) and `expire_dispute` (`GuardianActPending`) and blocks
  a second guardian act; a cancel or `DisputeUpheld` void decided inside the
  dispute window may execute after it. Dispute bonds are refunded only when
  a void executes.
- **Events.** `GuardianTransferProposed`, `GuardianChanged`,
  `GuardianTransferCancelled`, `VetoConfigSet`, `GuardianActScheduled`,
  `GuardianVetoCast`, `GuardianActVetoed`, `GuardianActExecuted` and
  `GuardianActDropped`; `GuardianAction` is still emitted when a void or
  cancel takes effect, immediate or executed.

The resolver never depends on `market-core`'s Rust crate — see
[ADR 0002](adr/0002-cross-contract-calls.md) for why, and what that trades
off.

| Site                     | Direction           | `Locked` / `TotalLocked` delta |
|--------------------------|------------------|------------------------------|
| `create_market`          | creator -> contract | `+= seed_amount`                |
| `buy`                     | trader -> contract | `+= collateral_in` (net + fee)      |
| `sell`                    | contract -> trader | `-= collateral_out`                |
| `redeem`                  | contract -> holder | `-= payout`                        |
| `claim_pool_remainder`    | contract -> creator| `-= payout`                       |
| `sweep_fees`              | contract -> recipient| `-= amount`                        |

Notes on the rules:

Holds the agents' pooled USDC and is the *only* path that spends it: an
agent calls `agent_create_market` / `agent_buy` / `agent_sell` /
`agent_buy_v2` / `agent_sell_v2` (always naming itself as the first
`agent` argument), the treasury checks the agent's role and its own
per-trade/per-market/daily caps plus the price limits, then calls
`market-core` itself as the trader/creator. This means the caps are a real on-chain limit on what the
automated agent can deploy — an agent's own key calling `market-core`
directly would just be trading its own separate funds, not bypassing a cap
on the treasury's money. The `*_v2` twins forward the same caps plus
market-core's deadline / limit-price bounds, so a revert from either layer
leaves the caps unchanged (the whole invocation is atomic).

Treasury `agent_split` / `agent_merge` forwarders are **not** implemented
yet (a non-goal of the split/merge change); agents that need the primitives
call `market-core` directly today. They can be added later as thin wrappers
that reuse the existing caps.

**Agents.** The treasury keeps a registry of up to `MAX_AGENTS = 16` agents,
each with an `AgentPolicy { roles, max_trade, max_daily, active }`. Roles are
a bitmask: `ROLE_CREATE` (`agent_create_market`), `ROLE_TRADE` (`agent_buy`,
`agent_sell` and their `_v2` twins) and `ROLE_SETTLE` (`redeem`,
`claim_pool_remainder`, `close_trade`, `agent_claim_lp_fees`, the `legacy_*`
recovery calls). The constructor registers its `agent` with every role and
the global caps; `scripts/deploy-testnet.sh` then proposes a separate maker
(`CREATE | SETTLE`) and trader (`TRADE | SETTLE`), so a leaked trader key
cannot create markets and a runaway trader cannot spend the maker's budget.
An agent's `max_trade` and `max_daily` sit under the global caps; both levels
are checked on every spend, and each agent has its own sliding daily window
(`agent_daily_usage`). `TradeAuthorized.agent` names the acting agent.
Positions are still pooled: market-core only ever sees the treasury, so the
per-agent state is usage, not ownership. `remove_agent` deactivates at once
(usage history kept), but at least one active `ROLE_SETTLE` agent must always
remain so open positions can be settled. Narrowing an active agent's policy
applies at once; adding, reactivating or widening one goes through the
timelock below (`set_agent` → `execute_agent` after `config_delay`).
`get_config()` survives as a deprecated view in the old `RiskConfig` shape,
whose `agent` is the first registered agent; a stored pre-registry config is
migrated lazily into `GlobalConfig` plus one full-role agent.

**Caps.** Four limits apply to every buy and market creation:

- `max_trade`: per call.
- `max_market`: lifetime capital ever committed to one market. Never freed,
  not by sells, redemptions or `close_trade`.
- `max_daily`: a **sliding** 24h limit. Usage is kept in 25 hourly buckets
  (`UsageWindow`, instance storage); a trade at hour `h` is accepted only if
  buckets `h-24 ..= h` plus the trade stay within `max_daily`. Every real
  24h interval falls inside those 25 hours, so no trailing 24h ever exceeds
  the cap. The rounding is conservative: a trade keeps counting for 24-25h.
  (The previous fixed window reset lazily, so `max_daily` could be spent
  just before a reset and again just after it.) `daily_usage()` keeps its
  `DailyUsage` shape (`day_start` is now the start of the oldest counted
  hour) and is side-effect free; `daily_usage_detail()` returns the buckets
  and `daily_headroom()` the remaining allowance.
- `max_net_exposure`: capital *currently* deployed across all markets. The
  treasury records collateral in (buys, creations) and out (sells,
  redemptions, pool remainders, LP fee claims) per market (`NetPosition`)
  and keeps a running `net_exposure() = sum(max(0, in - out))`. Profit in
  one market floors at zero and never offsets another. A sell frees net
  headroom but not lifetime headroom; `close_trade` changes neither;
  `migrate_markets` drops the markets from net accounting. Enforcement uses
  only these local counters (no extra cross-contract call on the hot path)
  and never a pool price: a spot-valued cap would let anyone pump a price to
  unlock headroom or crash it to block the agent. `market_valuation(id)`
  reports `cost_basis`, a manipulation-resistant `floor_value` (complete
  sets `min(yes, no)` plus `min(reserve_yes, reserve_no)` as unclaimed LP;
  the settlement value once final), an informational `spot_value`, and
  `at_risk = max(0, cost_basis - floor_value)`. Net accounting starts when
  the contract is deployed (missing entries read as zero). The treasury's
creator-side claims are split the same way the fees are: `collect_market_fees`
sweeps the **protocol portion** to the treasury, while `agent_claim_lp_fees`
claims the LP portion for markets the treasury created.

**Price limits.** Size caps do not stop the treasury buying YES at 99% in a
pool that was at 40% a moment ago (a buggy strategy, a compromised agent key,
a sandwich). A `PricePolicy { max_buy_price_bps, min_sell_price_bps,
max_impact_bps, max_slippage_bps }` (defaults 9500 / 500 / 500 / 200) is
enforced inside every agent trade, using market-core's own `get_price` so the
rounding matches what clients see:

- buys need the outcome's spot price `<= max_buy_price_bps`, sells need it
  `>= min_sell_price_bps`; `agent_create_market` needs `initial_yes_bps`
  within `[min_sell, max_buy]`;
- `min_shares_out` is raised to the same-transaction `quote_buy` minus
  `max_slippage_bps` (never below 1), and `max_shares_in` is capped at
  `quote_sell` plus `max_slippage_bps` (rounded up);
- after the trade, `|p_after - p_before| <= max_impact_bps`.

Because the quote runs against the same pool state as the trade, the quote
floor only protects the agent's own intent; the band is what stops a
front-runner (pushing the price out of band fails the trade), and the impact
limit bounds how far any single trade moves the pool. Large trades in thin
pools are rejected by the impact limit, so strategies must split them;
`max_trade` and `max_impact_bps` interact. market-core's `SlippageExceeded`
is remapped to the treasury's own `SlippageExceeded = 27`; other market-core
errors are re-raised with market-core's codes, which overlap the treasury's
numerically. The checks add three cross-contract view calls per trade: a
1 USDC `agent_buy` against a real market-core measured ~3.5M instructions in
`price_checks_cost_estimate_recorded`.

**Timelocked configuration.** The global caps (`GlobalConfig`: collateral,
market_core, `max_trade`, `max_market`, `max_daily`, `max_net_exposure`), the
price policy and agent policies change through propose/execute with
asymmetric rules: anything that only tightens (lower caps, a narrower band,
fewer roles) applies immediately; anything that loosens (any raised cap, a
new or widened agent, a changed collateral or market-core) waits
`config_delay` (at least one day, set at construction, can only grow via
`set_config_delay`) and is announced first by `ConfigProposed` /
`AgentPolicyProposed` / `PricePolicyProposed`. A proposal that lowers one
value and raises another is a loosening as a whole; split it to apply the
tightening at once. Execution (`execute_config`, `execute_agent`,
`execute_price_policy`) is permissionless once due, so it never depends on the
admin; `cancel_*` is admin-only. A tightening applied while a loosening is
pending leaves that proposal and its timer as they are. A collateral switch
is only allowed for an empty treasury (no balance, open markets or queued
withdrawals). A market-core switch leaves positions in the old core where they
are: the old core is recorded as legacy, `legacy_redeem` /
`legacy_claim_pool_remainder` recover them, and exposure for any later core
is kept under keys namespaced by core address (the original core keeps the
old `Market(id)` / `Net(id)` keys) so restarted market ids cannot collide.
The new core still needs its own `propose_treasury` handshake for fee sweeps.
This bounds
what a compromised admin can unlock *for the agents*; it is not a custody
control (see "Vault" and SECURITY.md).

**Operating modes (#150).** `Mode` is `Normal`, `Unwinding`, or `Paused`.
`Unwinding` rejects buys and market creation but permits sells by the agent
and by an optional admin-set `unwinder`; `unwind_sell` additionally enforces
the per-market `exit_floor` (default 0, admin `set_exit_floor` /
`set_default_exit_floor`) and records collateral returned in `unwound(id)`.
`Paused` rejects all spending. A tripped drawdown is stricter: every non-sell
operation fails until `acknowledge_drawdown`, while reduce-only sells remain
available, including in `Unwinding`.

**Delayed admin operations (#250).** Capital-moving or risk-loosening admin
ops use `AdminOp` with stable kinds: yield venue (0), yield allocation (1),
successor (2), market migration (3), drawdown config (4), PnL-window reset
(5), creation policy (6), and correlation caps (7). `propose_op` queues one
op per kind for `config_delay`; `execute_op(kind)` is permissionless, checks
`executable_at`/`expires_at`, and revalidates against current state;
`cancel_op(kind)` is admin-only. Tightening-only variants of the legacy
setters still apply immediately, and a successor proposal cancels a pending
migration so the destination cannot change under it.

**Correlated risk (#259).** Optional `CorrelationCaps` bound net cost-basis
exposure by market category and close-date bucket. Category indices follow
market-core's `Category` order and each market's metadata is cached on first
touch; `category_exposure` / `bucket_exposure` / `correlation_headroom` expose
the accounting. Caps are opt-in: with no stored `CorrelationCaps`, checks are
skipped so existing deployments keep their previous error precedence.
Loosening or changing `bucket_secs` is delayed, and `bucket_secs` cannot change
while correlated exposure is open.

**Multi-collateral (#151).** market-core keeps an allow-list of SEP-41
tokens (`add_collateral`, `set_collateral_enabled`) and snapshots each
market's token and max size at creation. Treasury creations, buys, deposits,
sells and settlement use that market's token; per-token `TokenCaps` and
sliding usage windows fall back to the global caps when absent. Only the
default collateral mints vault shares; other allow-listed tokens are donated
and tracked for that token's markets.

**Vault.** Deposits mint internal shares against a conservative NAV and
withdrawals burn them; there is no admin `withdraw`. `nav() = idle +
Σ floor(open markets) - queue_reserved`, where an open market's floor is its
complete sets `min(yes, no)` plus `min(reserve_yes, reserve_no)` for an
unclaimed LP role, and a final market counts its exact settlement value. The
directional part of a position is valued at zero, so trading against a pool
cannot raise NAV. The open-market index walked by `nav()` is bounded at
`MAX_OPEN_MARKETS = 12` (two market-core reads each; 16 already used ~40 MB
of the 40 MiB per-transaction memory limit); a buy or creation in a 13th
market fails with `TooManyOpenMarkets`, and markets leave the index once
redeemed and claimed. Share math rounds toward the vault and uses a virtual
offset (1,000 shares / 1 stroop) plus dead shares on the first mint against
donation-based share inflation; deposits must be at least `MIN_DEPOSIT`
(10 USDC). `request_withdraw` prices the shares at once, pays what free idle
collateral allows and queues the remainder as a FIFO ticket;
`claim_withdraw(ticket)` (permissionless, pays the owner) settles the head
ticket as capital returns, and agents can never spend `queue_reserved()`.
In `Mode::Emergency` (declared by the admin, only from an admin pause),
`emergency_withdraw` pays shareholders their pro-rata part of free idle
collateral without touching market-core; a drawdown halt or an ordinary pause
never opens it. See [ADR 0005](adr/0005-treasury-vault.md), "Operating modes".

**Migration to a successor treasury.** The treasury has no upgrade path, so
redeploying it (a bug fix, or anything the timelocked setters above do not
cover) means deploying a new contract. `set_successor(successor)`
(admin) records where value may go and emits `SuccessorSet`; then
`migrate_markets(market_ids)` (admin, **not** agent, delayed by
`config_delay` as admin op kind 3) moves the treasury's YES/NO position and,
if it is still the LP, its LP ownership for each listed market to the
successor in one bounded batch and emits `MarketMigrated` per market. The
auth model:

- The agent has no path: `set_successor` and `migrate_markets` are
  `require_admin`; the latter is also queued as a delayed `AdminOp`.
- The destination is fixed to the configured `Successor` — `migrate_markets`
  takes no destination argument, so even a compromised agent key cannot
  redirect value. It is still an admin power over shareholders' capital:
  migrated positions leave this treasury's NAV without compensation, so a
  compromised admin could move them to a successor it controls. The
  successor is visible on-chain via `SuccessorSet` before any
  `migrate_markets`, and SECURITY.md lists this as a known admin power.
- The treasury's calls to market-core's `transfer_position` / `transfer_lp`
  are *direct* calls, so market-core's `require_auth` on the treasury's own
  address is satisfied implicitly by the invoker rule — no
  `authorize_as_current_contract` entry is needed (unlike the nested token
  call in `authorize_token_pull`). This is proven by the
  `pitfall_migrate_market_needs_only_admin_auth` test, which permits only
  the admin's signature and no sub-invocations.

A migrated market's `MarketExposure` on the successor starts at zero and the
old treasury's entry is closed (`open = false`, amount preserved), so the
successor's caps apply to its own future activity — acceptable because the
cap is a per-deployment risk bound, not a market-level accounting value.
Successor-side acceptance (`accept_migration`) is deliberately not
implemented: it would record provenance only, and the events plus the
successor's own exposure records are enough for an off-chain dashboard
([wave-issue 08](wave-issues/08-treasury-exposure-dashboard.md)).

- `buy` locks `collateral_in = net + fee`, because `net` mints sets and
  `fee` accrues to the protocol/LP shares. The fee remains inside
  `locked` until `sweep_fees` / `claim_lp_fees` / `claim_pool_remainder`
  subtract it — it is never double-counted.
- `sell` burns gross sets and pays out `collateral_out`; the fee
  `gross - out` stays in the market's fee accrual, and the locked delta is
  only the cash actually leaving.
- `claim_pool_remainder` zeroes the reserves and subtracts the payout
  from `locked`. After this claim, `sets_minted`+`$fees_accrued` is no
  longer the correct figure for what the market still owes; the
  solvency report uses `locked` alone in that state.
- `sweep_fees` subtracts the swept amount from `locked`.
- Any negative result returns `Error::Overflow` (with a `debug_assert`
  in debug builds).

**Permissionless settlement & exposure release (#45).** Settle market capital
without depending on hot agent keys: `settle_market(caller, market_id)` is
permissionless and idempotent. It redeems the treasury's outcome-share position if
any, claims the LP remainder if the treasury created the market, marks market exposure
closed (`open = false`), and records realized proceeds under `Realized(market_id)`.
Calls to `market-core` use generated `try_` client methods so expected core errors
(`NothingToRedeem`, `AlreadyClaimed`, `NotFinal`) map cleanly to 0 or distinct treasury
errors without unhandled transaction aborts. Settlement operates in every operating mode
(stopping trading, not fund recovery).

**Realized PnL & auto-pause on drawdown (#46).** Cumulative losses across markets
are bounded by an automated drawdown guard. The treasury tracks collateral cost
(buys and market seeds) and proceeds (sells, redemptions, LP remainders) per market
(`MarketPnl`). PnL is realized once a market is final and all positions/LP claims are settled
(or via permissionless `realize(market_id)` for pre-close exits). A rolling window of daily
buckets advances lazily, summing net realized PnL across `window_days`. If `window_pnl < -max_drawdown`,
the contract records a drawdown halt in `ModeState` (emitting `DrawdownPause` and `ModeChanged`).
In `Mode::AgentsHalted`, buys and creations are blocked, but `agent_sell` and `close_trade` remain
open (reduce-only) to avoid trapping positions, and depositors keep their normal exit; the halt does
**not** open `emergency_withdraw`. Resuming is `resume_agents()` (admin), allowed only once the window PnL
has recovered or after `reset_pnl_window`, and it leaves any admin pause standing. Third parties
triggering settlements cannot manipulate loss magnitude, only realization timing. Protocol fees and
external donations are strictly excluded from PnL accounting.

**Market-creation risk controls (#47).** Market seeds are decoupled from trade caps
via a dedicated `CreationPolicy` (max seed, rolling creation count limit, close horizon
bounds, allowed category bitmask). Stored in instance storage with bounded bucket arrays
(`CREATION_BUCKETS = 24`), creation limits are enforced before any cross-contract calls.
Admin policy updates are tighten-only (`set_creation_policy`), preventing a compromised key
from instantly loosening rules without a redeploy.

**Blend lending integration & JIT liquidity (#48).** Idle USDC can be supplied to a
configured Blend pool (`set_yield_venue`, `allocate_to_yield`, `recall_from_yield`) up to
`max_allocation` while preserving at least `max_daily` in liquid collateral. Spending entrypoints
(`agent_buy`, `agent_create_market`) use Just-In-Time liquidity (`ensure_liquid`): shortfalls in
liquid reserves trigger an atomic withdrawal from Blend within the same transaction. If pool
utilization prevents withdrawal, the trade reverts cleanly (`YieldWithdrawFailed`, fail-closed).
NAV views (`available_capital`) account for liquid plus supplied capital, alongside `capital_breakdown`.
See [ADR 0006](adr/0006-blend-integration.md).

The nested-authorization pitfall this design implies, and how it's handled,
is documented at length in `contracts/treasury/src/lib.rs` (see
`authorize_token_pull`) and exercised by
`pitfall_agent_buy_requires_treasury_self_authorization_for_nested_transfer`
in the same file's test module — a test that's been verified to fail
without the fix and pass with it (see the commit history / docs/STATUS.md).

The global guard is the only check that can be made against the shared
ledger balance: a per-market figure cannot be verified on-chain because
the balance is shared across markets. Donations (anyone sending tokens
directly to the contract) make `balance > TotalLocked`, which is
normal and must not revert.

#### Treasury cap guarantees

What the caps actually promise, as checked by
`contracts/integration-tests/tests/treasury_caps_exhaustive` (below), so that
"daily cap" is not over-read. Auth is mocked in that search; wrong-caller
behaviour is covered by each contract's own tests.

**Guaranteed** (every reachable state of the searched alphabet, I1-I9):

| | Guarantee |
|---|---|
| I1 per call | A successful `agent_buy` spends at most `max_trade`. A successful `agent_create_market` seeds at most `max_seed` (the creation policy, which may exceed `max_trade`; it is also at most `max_market`). |
| I2 per market | Cumulative agent spend into one market, seed included, is at most `max_market`, for the market's whole life: it is never freed by sells or `close_trade`. `MarketExposure.amount` equals the observed sum of spends. |
| I3 daily | The treasury's reported window (`daily_usage`) never exceeds `max_daily` and equals the spends observed since its reported start. |
| I4 sliding 24h | In **any** interval `[t, t + 86_400)` the agent spends at most `max_daily`. The window is hourly buckets summed over the trade's hour and the 24 hours before it: effectively 24-25h, conservative and never permissive. |
| I5 pause | While the admin has paused, `agent_buy`, `agent_create_market`, `agent_sell` and `close_trade` all fail with `Paused`. `redeem` and `claim_pool_remainder` stay callable: they spend nothing and return capital. (A drawdown halt differs: reduce-only sells and `close_trade` stay allowed; not part of this search.) |
| I6 accounting | Treasury token balance = initial - Σ spends + Σ returns (sells, redeems, claims), from the operations' own parameters. |
| I7 sell neutrality | `agent_sell` changes neither the daily window nor any `MarketExposure`. |
| I8 | Net exposure stays within `max_net_exposure`. |
| I9 completeness | An operation within every observable cap succeeds, so a cap is not silently stricter than documented (this is what catches an off-by-one such as `>=` for `>` on `max_market`). |
| Atomicity | A failed call changes no observed quantity (balances, window, exposures, net exposure). |

**Not guaranteed:**

- *Admin actions are not agent spending.* `emergency_withdraw`, config
  changes after their timelock, and the market-core admin swapping the
  resolver or treasury role all bypass these caps by design. `request_withdraw`
  is shareholder-only and cannot exceed pro-rata NAV.
- *`max_daily` is not a calendar-day cap.* It is a trailing 24-25h cap, so the
  agent can be refused a spend that is a few minutes over 24h after a previous
  one. It is also not a cap on losses by itself: an agent may spend `max_daily`
  every 25 hours, and per market until `max_market`.
- *History: this used to be 2x.* The original fixed window reset to `now` at
  the first call after 24h, so an agent could spend `max_daily` just before a
  reset and `max_daily` just after (up to `2 * max_daily` in a short span). The
  sliding window fixed that; the explorer was written expecting to *report*
  that violation (I4) and now finds none. Mutating `BUCKETS` from 25 to 24
  brings I4 back with a depth-5 counterexample (5U spent in one 24h span
  against `max_daily = 4U`), pinned by the treasury unit test
  `explorer_i4_sequence_stays_within_max_daily`.
- *Prices and breakers are out of scope.* The search lifts the price policy;
  slippage, price band and impact are tested separately.
- *The search is bounded.* "Holds up to depth N over this alphabet", not a
  proof for all sequences, caps or market counts.

##### The search

```bash
cargo test -p integration-tests treasury_caps_exhaustive -- --nocapture          # depth 6
TREASURY_SEARCH_DEPTH=8 cargo test -p integration-tests treasury_caps_exhaustive -- --nocapture
TREASURY_SEARCH_ALPHABET=full ...                  # the complete alphabet
TREASURY_SEARCH_MARKET_CORE=wasm ...               # market-core in the Soroban VM
```

Operations: `agent_buy` and `agent_sell` on each market, `agent_create_market`,
`close_trade`, clock advances `{1, 43_200, 86_399, 86_400}` s, and admin
`Pause`/`Unpause`, over two pre-existing third-party markets (and up to two
treasury-created ones). Caps are in units `U` = 100 USDC (`MIN_SEED`): four
configurations (`max_trade/max_market/max_daily` = 2U/3U/4U, all equal to 2U,
a `max_seed` of 3U above `max_trade`, and markets that close after a day so
buys hit `MarketClosed`). Failures are never classified by error code alone
(a market-core error is re-raised under its own code, and e.g. `MarketClosed`
is 9, the same as the treasury's `InsufficientBalance`).

- *Order:* breadth-first, so the first violation is a shortest one, printed as
  a replayable test body (`f.buy(0, 2 * U); f.advance(86_399); ...`).
- *Memoization:* a canonical key of the behaviourally relevant state: pause
  flag, `now % 3600`, the window's buckets newest-first, the spends of the last
  25h by exact age (the history I4 needs), and per market the exposure, open
  flag, treasury share count (bucketed) and closed status. Absolute time is
  never in the key, and market reserves deliberately are not (they only decide
  whether a trade clears market-core, which the share bucket and closed status
  cover); including them makes almost every trade ordering a distinct state.
- *Symmetry:* the two pre-existing markets are interchangeable, so market
  summaries are sorted in the key, and an operation on a market whose
  summary equals a lower-indexed one is skipped.
- *Snapshots vs replay:* each child state is built either by re-running the
  path on a fresh world or by restoring an `Env` snapshot of the parent.
  Measured (`cargo test -p integration-tests -- --ignored branching_benchmark
  --nocapture`, depth 3): replay 7.4 ms/operation, snapshot 3.7 ms/operation,
  and the gap grows with depth because replay is O(depth). Both produce
  identical state counts; snapshot restore is used. Two non-obvious details:
  `Env::from_snapshot` always writes a test-snapshot JSON file when the `Env`
  is dropped on a *named* thread (every test thread is), which cost 7 minutes
  for 4,000 operations, so the search runs on unnamed threads (the SDK skips
  the write then); and native contracts are not part of a snapshot, so they are
  re-registered with their constructor turned into a no-op.
- *Market-core:* the deep search registers `market-core` natively for speed;
  `market_core_wasm_matches_native` runs depth 4 on the vendored wasm and
  asserts exactly the same states, operations and growth. The treasury is also
  native (the wasm artifact does not exist at `cargo test` time), i.e. the real
  contract code, not a mock.
- *Alphabet:* the default `lean` alphabet drops 1s clock ticks, `close_trade`,
  seeds that always fail the seed cap, sells with no shares and a second
  treasury-created market; `full` is the complete one and is for deeper runs
  (below).
- *Results* (depth 6, lean, native market-core, 8 threads): 9,940 abstract
  states, 115,208 operations, 103 s; no violation. `full`, depth 5: 7,653
  states, 130,218 operations, 98 s (measured). The work grows about 3.5-5x per
  depth, so `full` at depth 6 and `lean` at depth 8 are estimated at roughly
  8 and 20 minutes on 8 cores (not measured). The nightly workflow
  (`.github/workflows/treasury-search-nightly.yml`) runs a deeper search and
  keeps its output as an artifact; hosted runners have fewer cores, so expect
  a few times longer there.
- *Teeth* (recorded in the PR): `new_market > max_market` mutated to `>=` is
  reported at depth 2 as an I9 failure (`1U + 2U = 3U` is exactly the cap and
  must be allowed); deleting `assert_not_paused` from `agent_buy` is reported
  at depth 2 as an I5 violation (`f.pause(true); f.buy(0, 1 * U);`); the
  24-bucket window above is reported as I4 at depth 5.

### reasoning-registry

**Views.** `solvency_report(market_id)` returns a `SolvencyReport`
with the market's locked collateral, fees accrued, sets minted, and
 outstanding-claims upper bound (`sets_minted + fees_accrued` while
open or unclaimed, derived from `locked` alone after the LP claim),
plus `lp_claimed`. `global_solvency()` returns `(token.balance(contract),
TotalLocked)`. The per-market figure is an audit aid, not an enforced
check; the global guard is the enforced one.

**Misbehaving collateral.** A fee-on-transfer or rebasing SEP-41 token, a
Classic asset whose issuer has `AUTH_CLAWBACK_ENABLED` and claws back
from the contract, or a buggy custom collateral each make the contract hold
less than it owes. The balance-delta checks reject fee-on-transfer
collateral at the first inflow (`CollateralMismatch`). If the issuer claws
back between transactions, the next outbound transfer trips `Insolvent`.
That freezes payouts globally — intentional fail-safe behaviour, so the
shortfall is visible instead of silently draining other markets.

The contract has no upgrade path today (see `scripts/deploy-testnet.sh`), so
this is a new-deployment-only change: a redeployed market-core starts from
`TotalLocked = 0`. There is deliberately no admin setter to backfill the
counter for pre-existing markets, because that would be an obvious
privileged backdoor.

**Fee split and recipient snapshot.** `create_market` snapshots a
`FeeTerms { recipient, protocol_share_bps }` side entry per market, so
`set_treasury` / `set_protocol_fee_share_bps` only affect markets created
after them. Each trade's fee is split once at accrual time
(`math::split_fee`, protocol shares round up so `protocol + lp == fee`
exactly): the protocol portion accumulates in `Market.fees_accrued` and is
swept to the snapshotted recipient by the permissionless `sweep_fees`(old `FeesSwept` event kept for indexers, plus `FeesSweptTo`); the creator
portion accumulates in a `LpFees(market_id)` side entry, claimable any time
(before finality too) via `claim_lp_fees`, and also drained by
`claim_pool_remainder`. Markets created before this change have no
`FeeTerms` entry and fall back to the old behavior: recipient = whatever
`DataKey::Treasury` Holds at sweep time, `protocol_share_bps = 10_000` —
fully backward compatible, no migration transaction needed. The separate
LP balance (rather than adding fees to the reserves) is deliberate: it does
not move `k` or the price and maps directly onto the per-LP fee accumulator
of the future multi-LP design ([wave-issue 02](wave-issues/02-multi-lp-liquidity.md)).

#### Agent Lifecycle and Trace Annotations (#56)

The reasoning registry models an explicit lifecycle for agents and traces:
- **Agent lifecycle**: Agents hold `AgentRecord { status: AgentStatus, registered_at: u64 }`.
  - `Active`: Registered agent permitted to publish traces.
  - `Retired(at)`: Agent gracefully retired by admin (`retire_agent`) or the agent itself (`retire_self`). Retired agents cannot publish new traces, but their existing traces remain valid. Admin may call `reactivate_agent` to return a retired agent to `Active`.
  - `Revoked(effective_from, reason)`: Agent revoked by admin (`revoke_agent`) due to compromise or malfeasance. Revocations cannot be reversed or reactivated, preventing history laundering.
- **Trace flagging**: The admin can annotate suspect traces via `flag_trace(trace_id, reason)` and `unflag_trace(trace_id, reason)`. Flags are annotations appended to a bounded history (max 16 entries) and never modify or erase the underlying trace data.
- **Delegated availability flags (#325)**: Admin-registered reporters may call `report_unavailable(reporter, trace_id)` / `clear_unavailable(reporter, trace_id)` to raise or clear the fixed reason `unavail`. The reporter owns the flag via a separate `AvailabilityFlag` marker, so `clear_unavailable` can never remove an admin flag that happens to share the reason. One `AvailabilityToggle` timestamp per trace enforces `AVAIL_MIN_TOGGLE_SECS` (one day), protecting the 16-entry history from a flapping gateway. Reporter allow-list changes emit `AvailabilityReporterSet`; flags emit the same `TraceFlagged` / `TraceUnflagged` events as admin flags.
- **Trace verdict**: `trace_verdict(trace_id, received_hash)` evaluates validity in strict precedence:
  1. Not found -> `Err(TraceNotFound)`
  2. Hash differs -> `TraceVerdict::HashMismatch`
  3. Active flag -> `TraceVerdict::Flagged(reason)`
  4. Agent revoked with `trace.published_at >= effective_from` -> `TraceVerdict::AgentRevokedAfter(effective_from)`
  5. Otherwise -> `TraceVerdict::Valid`
- **Semantic tightening of `verify_trace`**: `verify_trace` returns `true` only if `trace_verdict` evaluates to `TraceVerdict::Valid`. Clients wishing to perform bare hash comparison without status checks can query `get_trace`.

#### Trace Action Validation and Market Reference Integrity (#55)

Traces reference concrete market actions validated against `market-core`:
- **Canonical Action Vocabulary**: `TraceAction` replaces free-form strings:
  | Action | Target Market | Description |
  | :--- | :--- | :--- |
  | `CreateMarket` | Issued `market_id` | Creation of a new market on-chain |
  | `ProposeMarket` | `NO_MARKET` (`u64::MAX`) | Off-chain market proposal prior to creation |
  | `Buy` | Issued `market_id` | Purchase of YES or NO shares |
  | `Sell` | Issued `market_id` | Sale of YES or NO shares |
  | `Skip` | Issued `market_id` | Evaluated market but took no trade action |
  | `Redeem` | Issued `market_id` | Redemption of winning or voided shares |
  | `ClaimRemainder` | Issued `market_id` | LP reclamation of unredeemed collateral pool |
  | `Resolve` | Issued `market_id` | Resolver or oracle resolution attestation |
  | `Other(Symbol)` | Issued `market_id` or `NO_MARKET` | Forward-compatible custom action; cannot shadow canonical action names |
- **Market Reference Validation**:
  - `market_core.market_count()` is checked via cross-contract read.
  - A referenced `market_id` must satisfy `market_id < market_count()`.
  - `ProposeMarket` requires `NO_MARKET` (`u64::MAX`), returning `Error::ProposalMustUseNoMarket` if given an actual `market_id`.
  - Canonical actions (`Buy`, `Sell`, etc.) reject `NO_MARKET` with `Error::MarketRequired`.
  - View function calls to `market_count()` remain functional even when `market-core` is paused.

#### Merkle-Batched Trace Anchoring (#54)

To slash per-decision publishing costs for high-frequency trading or extensive skip auditing:
- **Off-chain Batching**: Agents collect up to 4,096 trace hashes off-chain, compute a Merkle tree, and anchor the 32-byte root and manifest CID on-chain via `publish_trace_batch(agent, root, leaf_count, manifest_cid)`.
- **Cryptographic Specifications**:
  - **Second-Preimage Resistance**: RFC 6962 domain separation prefixes: leaves hash with `0x00 || trace_hash`, inner nodes hash with `0x01 || left || right`.
  - **Odd Node Promotion**: An odd child at any tree layer is promoted unchanged to the next level without duplicating or hashing with itself. When verifying an odd node, no proof element is consumed for that layer.
  - **Bounded Proof Length**: With `MAX_LEAVES = 4096`, proof length is strictly bounded to `MAX_PROOF_LEN = 12`. Any proof exceeding 12 elements is rejected with `Error::InvalidProof`.
- **Verification**: `verify_trace_inclusion(batch_id, trace_hash, index, proof)` and `compute_merkle_root(leaf_count, trace_hash, index, proof)` enable on-chain and off-chain (x402 verifier, agents) verification against canonical golden test vectors (`docs/vectors/merkle-v1.json`).

#### Ed25519-Signed Trace Attestations (#53)

To enable independent verification of trace authenticity without trusting the registry admin:
- **Dedicated Agent Signing Keys**: Agents bind dedicated Ed25519 public keys (`BytesN<32>`) to their on-chain identity via `add_signing_key(agent, public_key, proof_sig)`.
  - **Proof of Possession**: `proof_sig` proves ownership of the secret key by signing `"oracledesk-agent-key-v1" || network_id || registry_id || agent_xdr || public_key`.
  - **Key Binding & Lifecycle**: Keys are uniquely bound to agents (at most 4 active keys per agent) with full rotation history (`SigningKeyRecord { public_key, added_at, retired_at }`) tracked via `retire_signing_key`.
- **Domain-Separated Trace Attestation**: `publish_trace_signed(agent, market_id, action, trace_hash, ipfs_cid, signing_key, signature)`:
  - Message format: `"oracledesk-trace-v1" || network_id || registry_id || agent_xdr || market_id_be || action_tag || trace_hash`.
  - On-chain verification via `env.crypto().ed25519_verify`.
  - The attestation signature is stored under `TraceSignature(trace_id)` and queriable via `get_trace_signature` and `verify_trace_signature`.
- **Zero-Trust Offline Verification**: Any consumer holding the trace JSON and public key (e.g., an x402 subscriber or frontend auditor) can verify authenticity offline without RPC access or reliance on contract admin honesty.

**Known limitation**: Soroban RPC only retains a short window of historical
events. An indexer (Soroban events → Postgres, replayable) is required for
any UI that wants to list traces/trades older than that window — this is
one of the seeded `docs/wave-issues/`.

## Storage TTL policy

Soroban archives persistent/instance entries once their TTL runs out, and an
archived entry cannot be read or written until it is restored. Every contract
carries an identical `src/ttl.rs` (duplicated because contract crates cannot
depend on each other — [ADR 0002](adr/0002-cross-contract-calls.md)) with the
shared policy:

- Per-market entries (`Market`, `Position`, resolver configs, treasury
  exposure) are extended to `close_time` plus a 90-day settlement horizon,
  clamped to the network's `max_ttl()`. The threshold is half the target, so
  a frequently touched entry is only rewritten when its remaining TTL halves.
- Instance TTL is extended by every entrypoint that reads instance storage
  (30-day target, 7-day threshold); pure views over persistent entries stay
  read-only so indexer simulations keep read-only footprints.
- The registry classifies every key into a retention class and extends TTL
  on writes only; none of its views write ledger state (#329, below).
- The market-core `Settle` entry (outstanding shares, redemption deadline) is
  kept to the long-lived target — 365 days, clamped to `max_ttl()`. A market
  whose redemption deadline is more than one network-max TTL away can archive
  before it is finalized and needs touches or a restore first;
  `finalize_market` works after a restore, and the deadline is computed from
  on-chain state (`finalized_at + horizon_secs`), so a late finalization is
  still exact.
- The market-core `Oracle` entry and every written `Obs` slot are extended to
  the same close-time-aware target as the market's other entries. Unwritten
  ring slots are never extended and the read path skips missing slots, so a
  half-used ring costs nothing and never fails a read.
- Markets whose `close_time` is further out than `max_ttl` cannot be kept
  alive by a single bump and need periodic touches or the keeper described in
  [`docs/wave-issues/14-storage-ttl-keeper.md`](wave-issues/14-storage-ttl-keeper.md),
  which also covers TTL monitoring and the rent cost model.
### Reasoning-registry retention classes (#329)

The registry is an audit log whose entries live for very different times.
Every `DataKey` variant maps to exactly one class in
`contracts/reasoning-registry/src/retention.rs` (`class_of` is an exhaustive
`match`, so a new key without a class does not compile):

| Class | Keys | Target |
| --- | --- | --- |
| `Identity` | `Agent`, `AgentHead`, `AgentSigningKeys`, `KeyToAgent`, `SigningKeyHistory*`, `KeyRevocation`, `Consumer`, `AgentConsumer*`, `AgentDefaultConsumer`, `AgentMissedRevealCount` | `long_lived_target` (365 d, clamped to `max_ttl`) |
| `Audit` | `Trace`, `TraceLedger`, `TraceDecision`, `TraceLink`, `TraceSignature`, `TraceConsumer`, `Consumed`, `Flag`, `FlagHistory*`, `AgentTrace(seq)`, `MarketClose` | `audit_target(close_time)`; `long_lived_target` for `NO_MARKET` traces |
| `Index` | `MarketTrace*`, `AgentTraceAt`/`Count`, `MarketActionTrace*`, `KeyTraceAt`/`Count`, `AgentBatch*`, `AgentCommit*` | `max(existing TTL, target of the trace written)` |
| `Batch` | `Batch`, `BatchConsumer`, `TraceCommit` | `long_lived_target` |
| `Instance` | `Admin`, `PendingAdmin`, `NextId`, `NextBatchId`, `MarketCore`, `ConsumerScoping` | `ttl::bump_instance` on every mutating entrypoint |

`audit_target(close_time) = (close_time − now + SETTLEMENT_HORIZON_SECS +
AUDIT_MARGIN_SECS) / 5 s`, clamped to `max_ttl()`, with `AUDIT_MARGIN_SECS =
365 d` so a trace outlives market-core's default 365-day redemption horizon.
The close time is read from market-core once, on a market's first trace, and
cached in `DataKey::MarketClose(market_id)`.

**Writes only.** `get_trace`, `get_batch`, `agent_batch_at`, `trace_count`,
`traces_by_*`, `trace_verdict`, `agent_chain_head`, the signing-key and
signature views and the internal `load_agent`/`read_head` are pure reads, so
view simulations have read-only footprints and pay no rent. Publish paths
write every audit key at the trace's target and extend the three indexes and
their counts to at least that target, so an index never archives before its
newest trace. The agent's `Agent` and `AgentHead` entries are refreshed on
publish (`touch_identity`, half-target threshold).

**Instance liveness.** Views no longer bump the instance. The contract stays
invocable as long as some write (any mutating entrypoint, including the
archivist calls below) lands at least every 23 days (30-day target minus the
7-day threshold). Under view-only traffic, run `extend_traces([])` or any
archivist call on a schedule.

**Archivist entrypoints** (permissionless; the caller pays the rent; extend
only, never shorten; missing keys are skipped with `has()` because extending
a missing key panics):

- `extend_traces(ids: Vec<u64>) -> u32`: at most 32 ids. Extends each trace
  and all its side keys to its class target, returns how many entries it
  extended, and bumps the instance.
- `extend_index(key: IndexKey, from, to) -> u32`: at most 64 entries of
  `IndexKey::Market(id)`, `Agent(addr)` or `MarketAction(id, action)`; `to`
  is clamped to the index length. Each entry is extended to its trace's
  target and the count to the largest of those.
- `extend_agent(agent)`: the agent's identity entries, active key bindings
  and up to 32 signing-key history records.

`TooManyEntries` (3049) rejects an oversized call.

**Archived reads.** A paged view cannot skip an archived entry from inside the
contract: RPC simulation reports the entry as archived and the invocation
fails at footprint validation before contract code runs. Readers either
restore (the protocol's automatic restore via the simulation's
`restorePreamble`, or `stellar contract restore`) or fall back to per-id reads
around the gap. The x402 server maps a restore-required simulation to
`503 registry_restore_required` with `Retry-After`, never 404
(`x402/registry-trace-repository.ts`).

**Rent.** With the CAP-0066 formula cited in `ttl.rs` (`ceil(bytes / 1024) ×
ledgers × rate / 1215`, rate from 1 000 stroops/KB at the floor to 10 000 at
the target live-state size), one 1-KB rent unit costs:

| Days live | Ledgers | Floor rate | Target rate |
| --- | --- | --- | --- |
| 30 | 518 400 | 0.043 XLM | 0.43 XLM |
| 180 (today's `max_ttl`) | 3 110 400 | 0.256 XLM | 2.56 XLM |
| 365 | 6 307 200 | 0.519 XLM | 5.19 XLM |

Every registry entry is under 1 KB (a `Trace` is at most ~340 bytes, see the
`MAX_PAGE_SIZE` comment), so each costs one unit. A plain trace writes five
audit/index entries (`Trace`, `TraceLedger`, three index slots; the counts are
shared), so it costs 5 units: about 1.28 XLM (floor) to 12.8 XLM (target) to
keep for 180 days. A signed, chained trace adds `TraceLink`, `AgentTrace`,
`TraceSignature` and `KeyTraceAt` (9 units). These are upper bounds: the
protocol charges by exact entry size.

**Clamping.** `max_ttl()` (about 180 days on testnet and mainnet today)
clamps every target, so "until the redemption deadline" means "until
`max_ttl`, then archivists". That is why `extend_traces` is part of the
design rather than an extra.

**Migration.** Existing entries keep their current TTL. After upgrading, run a
one-off sweep over testnet ids `0..trace_count` in batches of 32:

```bash
for start in $(seq 0 32 $((COUNT - 1))); do
  ids=$(seq -s, "$start" $((start + 31 < COUNT - 1 ? start + 31 : COUNT - 1)))
  stellar contract invoke --id "$REGISTRY" --source archivist --network testnet \
    -- extend_traces --ids "[$ids]"
done
```

Resource scenarios: `registry.publish_trace.audit_class`,
`registry.get_trace.read_only`, `registry.traces_by_market.page25.read_only`
(both with zero write entries) and `registry.extend_traces.32` in
`docs/budgets/baseline.json`.

### router

A stateless address book (`RouterConfig { market_core, resolver,
reasoning_registry }`) plus atomic multi-step entrypoints, so a client cannot
half-apply a flow or point it at a hostile resolver (ADR 0009):
`create_and_reveal_signers` / `create_and_reveal_price` (create the market and
reveal its rule in one transaction; the commitment is computed locally from
the spec), `reveal_spec` (the deferred commit-now/reveal-later path),
`trade_and_publish_trace` (`buy_v2`/`sell_v2` with typed `TraceAction`, limits,
deadline and optional chain/signature, publishing in the same transaction),
and `agent_trade_and_publish_trace` (the same flow through a treasury verified
against the configured market-core). Both emit `TradeTraced` and return
`TradeTraceResult`. `buy_and_publish_trace` remains as a deprecated buy-only
wrapper. It holds no funds and has no admin.

### Governance: wiring, admin transfer, timelock

- **Authenticated wiring (ADR 0006).** `market-core` no longer lets the admin
  set the resolver/treasury directly. It `propose_resolver` /
  `propose_treasury`; the target must then prove, by calling back
  `market_core()`, that it is configured for this market-core before it takes
  the role. Every change emits `ResolverProposed`/`ResolverChanged` (and the
  treasury equivalents). Deploys are deterministic (`--salt`), so the real
  addresses are known before `market-core`'s constructor runs and there is no
  placeholder window.
- **Two-step admin transfer (ADR 0007).** All four core contracts (and the
  timelock) expose `propose_admin`/`accept_admin`/`cancel_admin_transfer` with
  a seven-day expiry. The new admin must accept, so a proposal to an address
  the operator does not control never lands; `new_admin` may be a classic
  multisig account, a smart-account multisig, or the timelock.
- **Timelock (ADR 0008).** `contracts/timelock` separates the proposer,
  canceller, executor and emergency roles and imposes a delay
  (`MIN_DELAY = 1 day`) between `schedule` and `execute`, with a seven-day
  execution grace and a `cancel` veto. `emergency` bypasses the delay for
  `set_paused(true)` / `cancel_proposal` only. Pointing the core contracts'
  admin at the timelock (deploy with `USE_TIMELOCK=1`, or migrate with
  `scripts/wire-timelock.sh`) removes any single key's ability to change a
  live market instantly.

## Off-chain pieces

- **x402/**: an Express service selling reasoning traces for ~$0.01 via
  `@x402/*`'s exact-payment Stellar scheme. Fetches the trace JSON (from
  IPFS or `reasoning-registry`'s configured store), recomputes its hash, and
  serves it only if the hash matches the on-chain record — see
  `x402/registry-trace-repository.ts`.
- **agents/**: `core/` is chain-agnostic (FPMM math including the
  price-impact quoting used to size trades under a breaker cap, trace
  building, strategy decisions with an optional impact clamp); `stellar/`
  is the only part that knows about Soroban, wrapping the generated
  bindings with a dry-run/live switch. The trader always quotes
  (`quote_buy`) immediately before submitting and derives non-zero
  `min_shares_out` / `limit_price_bps` bounds plus a deadline from it.
- **packages/bindings/**: generated TypeScript clients (`scripts/gen-bindings.sh`).

### Trader sizing

The trader's optional sized path computes an impact limit by binary-searching
the integer `calcBuy` curve, so it respects the contract's fee and
pool-favoring rounding rather than a floating-point reserve approximation.
It shrinks the fair-value probability by `FAIR_UNCERTAINTY_BPS`, maximizes
expected binary-settlement log wealth with existing YES/NO holdings, and
applies the rational `KELLY_FRACTION` (default 0.25). The result is further
bounded by `TRADE_SIZE_STROOPS`, treasury market/daily/capital headroom and
the market's `MAX_SETS` capacity. A report containing the inputs, intermediate
limits and binding constraint is included in the reasoning trace. `SLIPPAGE_BPS`
sets the minimum share output from the exact integer quote, while the trader
also re-quotes immediately before submission and applies a deadline.

The limit protects the estimated post-trade marginal price from crossing
`effective fair value - SIZING_BUFFER_BPS`; it cannot guarantee a fill if
another transaction changes the pool between the snapshot and execution.
**Trade bounds and circuit breakers.** Two layers of protection beyond the
share-count slippage parameters:

- *Deadline + limit price* (#12): `buy_v2` / `sell_v2` take a
  `deadline` (ledger **timestamp**, unix seconds) checked before anything
  else, and a `limit_price_bps` bounding the **average execution price**
  (`collateral_in / shares_out` for buys, `collateral_out / shares_in` for
  sells, fee included, compared by cross-multiplication). `0` means "no
  limit" for buys; for sells it is trivially satisfied and buys no
  protection. The original `buy` / `sell` remain as thin wrappers for
  backward compatibility (same body, no bounds).
- *Per-market breakers* (#10): `BreakerConfig { max_impact_bps, band_bps }`
  is snapshotted per market from an admin default (`set_default_breaker`,
  which rejects `band_bps < max_impact_bps` because that makes one trade
  cover the whole band). `max_impact_bps` bounds a single trade's
  |post − pre| YES-price move (`>` — a trade moving exactly the cap
  passes); `band_bps` bounds |post − ledger-open price|, with the reference
  stored in short-TTL **temporary** storage keyed by ledger sequence, so it
  resets by itself every ledger. 0 disables either check; legacy markets
  have no config and are unaffected. Breaker trips revert with
  `PriceImpactTooHigh` / `PriceBandExceeded` and — because Soroban rolls
  back an invocation's events on `Err` — emit **no** event (the error codes
  and the `would_trip`` / `breaker_config` / `breaker_state` views are the
  observability path; see the comment on `check_breakers`).

  *Worst-case lock cost.* The band cannot be ratcheted: the reference is
  the ledger-open price, so an attacker who pushes the price to the band
  edge only blocks further trades for the rest of that ledger (~5 s) —
  and pays the trading fee plus price impact to do it, which are both
  retained by the pool.

**Resolution and payouts.** `resolve(market_id, outcome)` sets the
final outcome once. `redeem` pays `payout` for a winning position and
burns it; `lp_claimed` gates `claim_pool_remainder`, which pays the
creator the residual value of the reserves and zeroes them. Both payouts
 are subject to the checked transfer and global solvency guard.

### IPFS trace storage

In live mode the agents store traces with `IpfsTraceStore`
(`agents/core/ipfs-store.ts`; selected by `TRACE_STORE`, see
`agents/core/trace-store-factory.ts`). The CID that goes on-chain in
`publish_trace(..., ipfs_cid)` is permanent, because `Trace` entries have no
update path. So the agent computes the CID itself and does not trust any
pinning provider to name the content:

- **Raw CIDv1.** The CID is a CIDv1 with the `raw` codec (`0x55`) and a
  sha2-256 multihash over the exact UTF-8 bytes `buildTrace` hashed
  (base32 lowercase, `bafkrei…`, 59 characters). Its multihash digest is
  therefore *equal to* `trace_hash`. A default `ipfs add` (dag-pb/UnixFS,
  chunked) would hash a protobuf wrapper instead and break that property,
  so kubo is called with `cid-version=1&raw-leaves=true&hash=sha2-256` and a
  1 MiB chunker, and traces are limited to one 1 MiB block.
- **Providers are verified, not trusted.** Any provider that reports a CID
  different from the local one (compared by value with `CID.equals`, not by
  string) fails the whole `put`. Pins go to a kubo RPC node and optionally an
  IPFS Pinning Service API (`POST /pins`, polled until `pinned`). Each
  provider is retried with jittered backoff, and at least `IPFS_MIN_PINS`
  must *confirm* the pin. Queued pins count only with `IPFS_ACCEPT_QUEUED=1`.
- **Retrievability is checked.** Before `put` resolves, the agent GETs
  `${IPFS_GATEWAY_URL}/<cid>` (the gateway x402 also reads), following
  redirects, with a byte cap and a timeout, and re-checks `sha256(body)`.
  The trade or market creation is only submitted after this succeeds. If
  pinning fails, the action is skipped and logged.
- The market-maker also pins a small metadata document (question, category,
  close time, trace hash and CID) and sets the market's `meta_uri` to
  `ipfs://<cid>`. `local://` URIs remain only in dry-run, or in live mode with
  `ALLOW_LOCAL_TRACE_STORE=1`.

**Verifying without fetching.** A buyer holding `(trace_hash, ipfs_cid)` from
the registry can decode the CID: version 1, codec `0x55`, multihash code
`0x12` (sha2-256), length 32. The 32 digest bytes must equal `trace_hash`.
With `multiformats`:
`Buffer.from(CID.parse(cid).multihash.digest).toString("hex") === trace_hash`.
After fetching, `sha256(body) === trace_hash`, as `x402/trace-verification.ts`
checks, proves the bytes are the ones the agent committed to.

**Availability as an operated service (#325).** `runtime/wiring.ts` creates one
`createTraceStore(env, mode)` store per process and passes it to the maker,
trader, watcher and availability tasks, so live mode can no longer publish a
`local://` CID by accident. The opt-in `availability` task walks the registry's
trace ids from a persisted cursor, verifies every response against the CID
multihash (or the trace hash for legacy dag-pb), and re-pins from an atomic
local archive of verified bytes through the same `PinProvider`s before
re-probing. A wrong-body response is a `mismatch` even if another gateway
serves the right body, and the gateway is recorded. After configured time and
distinct-tick thresholds it submits `report_unavailable` with a dedicated
reporter key; recovery clears only that reporter's own flag. x402 runs no
availability monitor — the former scanner was dead code that probed one id in
a hundred, never hashed its responses and POSTed CIDs with no bytes to re-pin —
so it was removed. See `docs/agent-runtime.md`, "Trace availability".

### Event triggers (agents) vs. the event indexer

`agents/core/events/` (#105) lets agents react to contract events instead
of waiting for their next scheduled run. It is a **trigger system, not an
indexer**, and the two must not be confused:

| | Event triggers (`agents/core/events`) | Event indexer (`docs/wave-issues/06-event-indexer.md`) |
| --- | --- | --- |
| Purpose | Wake an agent when something it cares about happens | Durable, queryable history for UIs and analytics |
| Storage | One checkpoint per network and contract set: `{cursor, lastLedger}` plus recently processed event ids, in `EVENTS_STATE_DIR` | Every event, in Postgres |
| History | None. Starts at the latest ledger; never replays | Replayable from any ledger it has stored |
| Retention gap | Detected; triggers a full state resync from chain reads | Is the thing it exists to cover |
| Source of truth | Chain state, re-read before every action | Its own tables |

Flow: `EventSubscriber` polls `getEvents` (cursor pagination, filters
checked against the RPC's limits, failed contract calls dropped) and hands
each page to the `Dispatcher`. Events are decoded with the binding specs
(`decode.ts`, via the SDK's `Spec.parseEvent`) into a typed
`OracleDeskEvent`, with an `Unknown` variant for anything else.

- **At-least-once delivery.** A page's checkpoint is written only after
  every handler finished (or the event was dead-lettered). A crash in
  between redelivers the page, so handlers are idempotent and an LRU of
  processed ids, saved with the checkpoint, drops repeats.
- **Ordering.** One market's events run in order; different markets run
  concurrently up to `EVENTS_CONCURRENCY`.
- **Failures.** A handler is retried with exponential backoff up to
  `EVENTS_MAX_ATTEMPTS`, then the event goes to
  `<EVENTS_STATE_DIR>/dead-letter.jsonl` and the page moves on.
- **Idle polls** still advance `lastLedger`, so a quiet stretch is not
  mistaken for a retention gap.

Handlers (`handlers.ts`): `TradeReevaluate` queues a market for the trader
after a trade of at least `EVENTS_TRADE_THRESHOLD` stroops (re-reading the
market first); `ProposalWatch` alerts on a `ResolutionProposed` where the
treasury holds a position and the resolver still reports the proposal as
standing (cancellations emit no event), with the dispute deadline computed
from the proposal's ledger timestamp; `FinalityTracker` marks markets final
on `MarketResolved`, `ResolutionFinalized` or `PriceResolution`; and the
resync handler re-evaluates every tradable market after a gap.

`npm run trader -- --follow` runs this loop (`runtime/follow.ts`); without
`--follow` the trader behaves exactly as before.

### Cross-market arbitrage (agents, #108)

Independent FPMM pools can price related markets inconsistently. With
`ARB_ENABLED=1` the trader runs an `arbitrage` task
(`runtime/tasks/arbitrage.ts`) over the relations in `ARB_RELATIONS_FILE`:

```json
{ "relations": [ { "id": "btc-100k-implies-90k", "type": "implies", "a": 12, "b": 7,
    "resolution": { "a": { "mechanism": "price", "source": "reflector:BTC/USD" },
                    "b": { "mechanism": "price", "source": "reflector:BTC/USD" } },
    "voidCorrelation": "joint", "maxCloseSkewSecs": 0 } ] }
```

- **Relations** (`core/strategies/arbitrage.ts`): `implies` (P(A) <= P(B)),
  `complement` (P(A) + P(B) = 1) and `exclusive` (P(A) + P(B) <= 1). A
  relation is rejected unless both markets exist and are open, their close
  times are within `maxCloseSkewSecs`, and both declare the *same*
  resolution mechanism and source; a declared `resolutionHash` must equal
  the market's on-chain commitment. The file's canonical sha256 (the graph
  hash) is recorded in every trace.
- **Planning**: for each pair of legs, a payoff table over every outcome the
  relation allows, plus void scenarios (`joint`: both void together;
  `independent`: either may void alone, paying half per share), gives the
  worst-case payout, measured on top of existing treasury holdings. Costs
  are exact integer FPMM collateral (`collateralForShares`: fees, price
  impact and rounding). The share count is found by integer ternary search
  and a +/-64 verification scan, inside `max_trade`, remaining `max_market`
  headroom, the rolling `max_daily` and `ARB_MAX_NOTIONAL`, and must clear
  `ARB_MIN_PROFIT_STROOPS` and `ARB_MIN_PROFIT_BPS`.
- **Risk** (`core/risk.ts`, `checkArbPlan`): treasury caps and existing
  exposure; `ARB_MARKET_HEADROOM_BPS` of each market's `max_market` kept free
  for later hedges; `ARB_MAX_UNHEDGED_STROOPS` caps the first leg, which is
  the exposure left if the second never fills; `ARB_MAX_OPEN_LEGS` and
  `ARB_MAX_UNWIND_RETRIES` bound concurrent legs and unwind attempts.
- **Execution** (`core/strategies/arb-executor.ts`): treasury calls are not
  atomic, so the legs are sequential. The less liquid market goes first,
  re-quoted and bought with `min_shares_out` = the planned shares. The second
  market is then re-read; if its cost rose by more than `ARB_MAX_LEG_LOSS`
  the first leg is sold back with `agent_sell`, otherwise the second leg is
  bought. Every step is journaled before and after submission in
  `ARB_JOURNAL_FILE`, and the next run finishes or unwinds any plan a crash
  interrupted, settling ambiguous submissions from the treasury's positions.
  A trace with the relation, graph hash, snapshots, plan and leg results is
  published when a plan completes or is unwound. Dry-run only plans and logs.

**Residual risks.** Between the legs the treasury holds one side naked: a
fast move can cost up to `ARB_MAX_LEG_LOSS` plus the unwind's price impact,
and if every unwind attempt fails the leg stays open (`ARB_UNHEDGED` is
logged and the plan closes as `unwind-failed`). The relation file is
trusted: a wrong relation produces confident, wrong trades, which is why
compatibility must be declared and is checked against the chain.

### Dispute economics and the proposal watcher (agents, #275)

On a `SignersDisputable` market a dispute escrows `dispute_bond` of the
collateral token. The contract pays **no reward**: a bond is *refunded* to the
disputer if the ruling overturns the proposal (or the escalation timeout
lapses, which voids the market), and *forfeited* to market-core's treasury if
the proposal is upheld. A challenger therefore cannot profit from disputing; it
can only protect a position it already holds. That is why the `watcher` task
(`runtime/tasks/watcher.ts`, see [agent-runtime.md](agent-runtime.md#proposal-watcher))
runs on a dedicated key with a capped bond budget and disputes only when the
exposure it protects, weighted by its confidence, outweighs the bond it
risks; with no treasury position on the right side, it never disputes. It does
not attest, does not act as an escalation committee member, and is a
safety net for the treasury's own capital, not a general-purpose oracle.

## Resolution bounties (#149)

The resolver now holds funds: `fund_bounty` escrows the market's collateral in the resolver, one funder per market. `resolve_price_for` and `finalize_signers_for` pay the escrow to the caller that makes the market final, in the same invocation as the resolution, so a failed resolution pays nothing. `guardian_void_market` refunds an unpaid escrow to its funder. `reclaim_bounty` returns an unpaid escrow after a plain (unpaid) finalization. No entrypoint lets an admin withdraw escrow. `set_bounty_token` accepts only market-core's collateral address. This is a new trust surface: the resolver's escrow balance is outside market-core's solvency invariant, and the resolver's instance and bounty entries are TTL-extended on touch.

## Outcome tokens (#146)

A market position can be wrapped into a standard SEP-41 token, so shares can move to other wallets and into the wider Stellar ecosystem. The normative clauses are in `docs/spec/`; this section describes the design.

- **`market-core.transfer_position(from, to, market_id, outcome, amount)`** moves shares between two market-core positions. `from` must authorize. It is allowed until the market is closed out.
- **`outcome-token`** (one contract per `(market, outcome)`) is a SEP-41 token. Its own market-core position backs its supply, so `total_supply` equals that position before redemption. Only the factory may mint, unwrap, and redeem. Holders may transfer, approve, and burn. Burning is an unwrap: the shares go back to the burner's position.
- **`outcome-token-factory`** derives each token's address from `sha256("oracledesk.outcome-token.v1" || market_id_be || outcome_byte)`, so clients can compute it before deployment. `deploy_token` is idempotent. `wrap` and `unwrap` move shares in and out. `redeem_wrapped` pays a holder their pro-rata share of the market's payout: 1:1 for the winning outcome, half (rounded down) for a void market, and zero for the losing outcome.

Auth for `wrap`: the holder signs the `wrap` invocation, and the nested `transfer_position` (holder to token) is a sub-invocation the holder also authorizes. The token calls market-core as its own direct caller, so its outgoing transfers need no extra auth entry.

Redemption happens once. The first `redeem_wrapped` redeems the token's whole market-core position and records the payout with the supply at that moment. Each holder's payout is their balance times that payout, divided by that fixed supply. Wrapping and unwrapping are closed after redemption.

Known limits: the void payout rounds down, so one unit of dust per void can stay in the token. A token redeemed after market-core's redemption window closes cannot be redeemed. The factory does not check that `collateral` matches market-core's collateral; the deployer must pass the right address.

## Known limitations (see docs/STATUS.md for the full, current list)

- Testnet only; unaudited.
- No indexer yet — anything needing historical events beyond RPC's
  retention window has no on-chain-native way to query them.
- Agent-vs-agent liquidity: nothing here stops multiple independent agent
  deployments (this repo's or a fork's) from trading against the same
  market-core markets; the treasury's caps bound one agent deployment's own
  risk, not systemic market behavior.
- MAX_SETS griefing via `split`: an attacker can split up to `MAX_SETS` and
  block further `buy` calls (`MarketTooLarge`) at the cost of locking that
  much collateral, then merge out risk-free. See the split/merge section
  above for why the shared cap is kept.

### x402 payment preparation, settlement and replay

Set `REASONING_REGISTRY_CONTRACT_ID` to enable the unpaid `GET /traces` metadata
listing. `STELLAR_RPC_URL` and `STELLAR_NETWORK_PASSPHRASE` select the registry's
network. The `TRACE_RECORDS_JSON` fallback does not serve listing routes.
The metadata listing does not expose IPFS CIDs.

The optional shared-store adapter uses `X402_STORE=memory` by default.
Callers can opt into `X402_STORE=redis` with `REDIS_URL` and the optional
`ioredis` dependency. These settings are separate from `X402_LEDGER`; the
shared-store adapter is not used by the current server bootstrap.

For a standalone clean install under `x402/`, use `npm ci --workspaces=false`
to select the service's lockfile rather than the parent npm workspace.

One HTTP resource server advertises all effective Stellar networks. Each
facilitator client is scoped to its configured network even if `/supported`
advertises others; API keys never cross those scopes. Startup defaults to
requiring every configured network. `X402_REQUIRE_ALL_NETWORKS=false` probes
and drops unavailable networks, logs structured warnings, and still refuses
startup if none remain. The process awaits initialization before listening.

For a fresh purchase the trace path is: registry lookup → bounded IPFS fetch →
raw-byte hash verification → JSON parse and response encoding → durable ledger
claim → facilitator verification → durable `settling` transition → settlement →
durable receipt → delivery. No trace bytes are sent before settlement succeeds.
`@x402/*` are pinned to 2.26.0; requirements and scheme capabilities support only
`authorization`. Upfront payloads are rejected. `X402_TRACE_LOAD_TIMEOUT_MS`
(default 10 seconds) bounds the entire preparation phase, including repository
lookup and body reads, and must be less than half `X402_MAX_TIMEOUT_SECONDS`
(default 60). An unpaid unknown trace gets 404 rather than a payment challenge;
this permits enumeration of IDs that are already public in the registry.

The default ledger is SQLite (`X402_LEDGER_PATH`, default `.x402-ledger.sqlite`),
with WAL, FULL synchronous durability, a unique payment ID and compare-and-set
state updates. `X402_LEDGER=memory` provides the same interface for tests or
explicitly ephemeral sessions. A payment ID hashes the network plus the inner
Stellar transaction hash; fee-bump wrappers and base64 whitespace do not create
new purchases. A stored claim binds it to trace, recipient, network, amount,
asset and requirement settings before verification. Concurrent duplicates get
409 with `Retry-After: 2`; cross-resource or changed-price reuse gets 409.

States are `verifying → settling → settled → delivered`, with `failed` for
known pre-submission failures, `failed_unconfirmed` for facilitator failures
after submission (reconcilable), `failed_final` for confirmed on-chain
non-settlement, `needs_operator` for retention gaps, and `indeterminate` for
timeouts or interrupted settlement. The durable transition runs outside SDK
hooks because 2.26.0 logs thrown hook errors and can continue. No ledger write
means no settlement attempt. Startup no longer clobbers in-flight payments
(`reconcileStuck(0)` removed); instead, an age-based reconciliation interval
(`X402_RECONCILE_MS`, default 30s) selects only entries older than the
settlement bound (`maxTimeoutSeconds + facilitatorTimeoutMs`), so live
requests owned by another replica are never touched.
A settlement timeout returns 502 without content. Other SDK failures retain
standard HTTP instructions and payment challenge headers.

### x402 observability (#328)

Every log line is structured pino JSON with a `reqId` (an inbound
`X-Request-Id` matching `^[A-Za-z0-9-]{8,64}$` is reused and echoed);
payment-path lines also carry `paymentId`, `traceId` and `network`.
Payment payloads (signed authorisations), facilitator API keys,
`Authorization`/`Cookie` headers and HTTP-client error bodies are redacted or
dropped by the serializer, and messages are constant strings so nothing is
interpolated past the redactor. Every failure is classified into a typed
`X402Error` with a stable status and `{ error, message }` body; a registry RPC
outage is `503 registry_unavailable`, not 404. Prometheus metrics are served
by a separate listener on `METRICS_PORT` with closed label sets only. The
metric names, labels, error-code table and scrape config are in
[`x402/README.md`](../x402/README.md). The verify-then-settle order and the
durable `verifying → settling` CAS are unchanged: timers use
`performance.now()` deltas and add no awaits between the CAS and the
facilitator call.

### x402 signed delivery receipts (#330)

When `X402_RECEIPT_KEYS` is configured, every settled payment gets one
Ed25519 receipt signed by the server, binding payment id, settlement tx,
trace id and hash, verdict at sale, amount, asset, network, `payTo`, payer and
`settledAt`. The encoding (`oracledesk-x402-receipt-v1`) is length-prefixed
fields, never JSON, so the signed bytes are identical in every runtime:

```text
msg = "oracledesk-x402-receipt-v1" || 0x00
    || field(1, kid) || field(2, network) || field(3, paymentId hex)
    || field(4, settlementTx hex) || field(5, traceId decimal) || field(6, traceHash hex)
    || field(7, verdict tag[:reason]) || field(8, amount decimal base units) || field(9, asset)
    || field(10, payTo) || field(11, payer) || field(12, settledAt unix secs decimal)
field(tag, s) = u8 tag || u32be(len(utf8(s))) || utf8(s)
receipt = base64url(msg) + "." + base64url(ed25519_sign(sha256(msg)))
```

Hex is lowercase without `0x`, decimals have no leading zeros, and `amount`
stays a decimal string (it may exceed 2^53). The verdict is `unchecked` when
no registry verdict was taken at sale.

- **Exactly once.** The route computes `settledAt` and the receipt after the
  facilitator settles and persists both in the single `settling → settled`
  CAS. Ed25519 is deterministic, so a replica that loses the CAS would have
  produced the same bytes; it discards its copy. Replays return
  `entry.receipt` and never re-sign. Entries settled before receipts existed
  are signed once on their first replay (`settledAt` from the entry's
  `updatedAt`) and marked `receiptBackfilled` outside the signed fields.
- **Delivery.** `X-OracleDesk-Receipt` header plus `"receipt"` in the JSON
  body on delivery and replay. `GET /receipts/:paymentId` re-serves it to
  whoever presents the original `PAYMENT-SIGNATURE`; unknown, unsettled and
  mismatched requests all get the same 404, so the route is not an oracle for
  payment existence.
- **Keys.** `GET /.well-known/oracledesk-x402-keys.json` publishes
  `{ kid, publicKey, notBefore, notAfter? }` for every key
  (`Cache-Control: public, max-age=300`); `kid` is the first 8 bytes (hex) of
  `sha256(publicKey)`. Rotate by adding the new key, then setting `notAfter`
  on the old one. Retired keys stay listed indefinitely, or their receipts
  become unverifiable; removing a key declares it compromised. A receipt
  verifies only if its `settledAt` is inside the key's
  `[notBefore, notAfter)` window.
- **Clock.** `settledAt` is the issuing server's clock, not ledger close time;
  `settlementTx` lets a verifier look the ledger time up.
- **Fail fast.** Invalid keys, or `X402_RECEIPTS=required` with no keys, stop
  startup: the server never settles payments it cannot receipt.

Golden vectors (including negative ones) live in
`docs/vectors/x402-receipt-v1.json`, generated by `x402/receipt-vectors.ts`.

### On-chain reconciliation (#300)

At claim time the ledger persists the auth nonces, payer address, expiration
ledger, and inner transaction hash for each Soroban address credential. The
facilitator's transaction hash is persisted on both success and failure paths.
A reconciler (`x402/settlement-reconciler.ts`) runs on a timer and, for each
`indeterminate` and `failed_unconfirmed` entry, decides its fate from chain
state:

1. If any auth nonce is consumed (Soroban temporary ledger entry exists) →
   `settled` (reason: `chain:nonce`).
2. If the facilitator's transaction hash resolves to `SUCCESS` → `settled`
   (reason: `chain:tx`).
3. If all nonces are not consumed and `latestLedger > maxLedger + 10` →
   `failed_final` (reason: `chain:expired_unconsumed`). The buyer can pay again.
4. If a nonce is `unknown` (temp entry evicted after expiry), fall back to
   `getTransaction` for the facilitator tx, then to SEP-41 transfer events
   matching `amount` and `payTo` in `[claimLedger, maxLedger]`. If none found
   and RPC retention covers the window → `failed_final`; otherwise
   `needs_operator`, surfaced through `GET /admin/payments/:paymentId`.

All transitions are CAS-guarded (`ledger.transition(id, [from], to, patch)`),
so concurrent reconcilers racing produce one winner. `settled` entries
reached through reconciliation are replayable — the stored response body and
trace bytes are delivered on the next request.

Settled/delivered retries return the original stored body and PAYMENT-RESPONSE
without another facilitator call or gateway fetch. The original raw bytes are
stored and hash-checked again on replay, so a changed registry record cannot
change what was purchased. A *new* payment expires at its persisted deadline,
bounded by transaction time bounds or maxTimeoutSeconds (expired: 402), and its
finite ledger bounds and Soroban authorization expirations are checked against a
live ledger using the corresponding `STELLAR_TESTNET_RPC_URL` or
`STELLAR_MAINNET_RPC_URL` (no anchor: fail closed). A *settled* payment is
instead replayable for `X402_REDELIVERY_WINDOW_SECS` (default 900) after
settlement, independent of those authorization bounds, so a buyer whose download
failed after being charged can re-fetch with the same payment; after the window
the replay gets 410. Database/state conflicts are never auto-settled again.

#### Refunds for undelivered payments (#279)

A first delivery is recorded (`delivered`) only when the response finishes; a
client abort or crash between settlement and `finish` leaves the entry
`settled`. A replay claims delivery with a CAS (`settled → delivered`) *before*
sending, so a re-download racing the refund sweeper yields exactly one outcome:
delivered (never refunded) or `refund_pending` (the replay answers 410).

With `X402_REFUNDS_ENABLED=1` the server runs a sweeper every
`X402_REFUND_SWEEP_MS` (default 60 s, at most `X402_REFUND_BATCH`, default 10,
entries per tick; stopped on SIGINT/SIGTERM before the ledger closes). An entry
is refund-eligible when it is `settled` with no `delivered` transition, has a
`settlementTx` and a valid `G...`/`C...` payer, and its redelivery window has
passed. States: `settled → refund_pending → refunding → refunded |
refund_failed`, each a ledger CAS. The refund is a SEP-41
`transfer(refund_account, payer, amount)` on the payment's own asset contract,
built from the dedicated account `X402_REFUND_SECRET` (the server never holds
`payTo` keys), simulated, assembled and signed; its hash and signed XDR are
written to the `refunds` table **before** `sendTransaction`, and the executor
polls `getTransaction` until SUCCESS/FAILED or the transaction's time bound. On
restart a `refunding` entry is resumed by hash: a known outcome is recorded, an
unknown hash is waited on until its time bound passes and only then rebuilt
with a fresh sequence number, so one payment never yields two refund
transactions. RPC and passphrase come from the entry's network. Failed
simulations or transactions retry with backoff up to
`X402_REFUND_MAX_ATTEMPTS` (default 5), then end in `refund_failed`.

Payments above `X402_REFUND_AUTO_APPROVE_MAX` (base units, default 1000000 =
0.1 USDC) and any refund that would push the rolling `X402_REFUND_WINDOW_SECS`
(default 86400) total above `X402_REFUND_WINDOW_CAP` (default 100000000) park in
`refund_pending` with `refundReview` set (the cap logs
`x402_refund_cap_reached`). Operators use `GET /admin/refunds?state=&cursor=`
and `POST /admin/refunds/:paymentId/approve|reject` (same bearer token as the
payments endpoint). The SQLite ledger is at schema version 2: the v1 → v2
migration adds the `refunds` table and a `payments(state, updated_at)` index in
one transaction, and unknown versions are still refused. Disputes about the
content of delivered traces are out of scope here.

`GET /admin/payments/:paymentId` requires `Authorization: Bearer X402_ADMIN_TOKEN`
and is disabled if unset. It returns purchase state and transaction/payer fields,
with raw trace bytes, response content and requirement keys redacted. The SQLite
file is permissioned to its owner and git-ignored. Back it up as sensitive
purchase history. The admin view also shows `refundId`/`refundTx`. This design
supports one service process (one writer per ledger file); shared multi-instance
locking and automatic indeterminate reconciliation remain separate work.

### Weighted-key markets can void (#326)

Weighted-key committees sign off-chain Ed25519 attestations. The v1 message
(`oracledesk-attest-v1`) can only carry Yes/No; `submit_signatures_v2` accepts
the v2 message (`oracledesk-attest-v2`, see `docs/agent-signing.md`), whose
outcome byte can also be `Invalid`. Invalid weight is tallied per round like
Yes/No, displaces a pending Yes/No proposal once (the address-based rule), and
`finalize_signers` on an Invalid proposal voids the market (`CommitteeVoided`,
whose `invalid_count` is the Invalid *weight* for weighted markets). A key
signs at most once per round across all outcomes and both versions.

### Trace action/state validation (#322)

The reasoning registry checks each single-trace publish (`publish_trace`,
`publish_chained_trace`, the signed variants and `commit_trace`) against the
live state of market-core and the resolver, through `#[contractclient]`
mirrors (no vendored wasm). `now` is the ledger time and `G` the admin-set
grace (`set_action_grace`, default 3,600 s, at most 86,400 s):

| Action | Requirement | Error |
| --- | --- | --- |
| `ProposeMarket` | `NO_MARKET` | `ProposalMustUseNoMarket` |
| `CreateMarket` | creator is the agent or a registered consumer, `now <= close_time` | `NotMarketCreator`, `MarketClosed` |
| `Buy` / `Sell` | `status == Open` and `now < close_time + G` | `MarketClosed` |
| `Skip` | market exists | `UnknownMarket` |
| `Redeem` / `ClaimRemainder` | `status != Open` (Void is final) | `MarketNotFinal` |
| `Resolve` | `now >= close_time` and `resolution_role(market, agent, signing_keys(agent)) != None` | `MarketNotClosed`, `NotResolutionSigner` |
| `Other(sym)` | allow-listed by `set_other_action`; its `OtherRule` decides `NO_MARKET` | `UnknownOtherAction` |

A Buy/Sell trace published after `close_time` (inside `G`) is stored with a
`TraceLate` side flag and `trace_verdict` reports `TraceVerdict::Late` when the
hash and flags are otherwise valid. The resolver is read as market-core's
current `get_config().resolver`. Committee membership is checked against the
market's bound epoch at publish time. Batched (Merkle) traces are not checked
per leaf.

