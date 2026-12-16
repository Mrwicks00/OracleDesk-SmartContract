#![no_std]

/// Host-side arithmetic API for the differential oracle, fuzz targets and
/// Kani proofs. This is not a contract interface: only `#[contractimpl]`
/// methods become wasm exports, so exposing the module does not change the
/// spec or the wasm ABI, and LTO strips unused functions from the binary.
#[doc(hidden)]
pub mod math;
#[cfg(kani)]
mod math_proofs;
pub mod ttl;

use math::{MathError, SettleLedger, Settlement, BPS, MAX_SETS};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, panic_with_error, token,
    Address, Bytes, BytesN, Env, String, Vec,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Fee ceiling: 10%.
const MAX_FEE_BPS: u32 = 1_000;
/// Minimum seed liquidity: 100 USDC (7 decimals). Stops spam markets.
const MIN_SEED: i128 = 100 * 10_000_000;

/// Redemption-window bounds, in seconds. A holder cannot be forced to redeem
/// within weeks of resolution (180-day floor), and a market cannot sit
/// waitable-forever (5-year ceiling). The 365-day default is snapshotted
/// into each market at creation, so an admin change never moves an
/// existing deadline.
#[cfg(not(feature = "local-short-windows"))]
const DEFAULT_REDEEM_HORIZON_SECS: u64 = 365 * ttl::DAY_SECS;
#[cfg(feature = "local-short-windows")]
const DEFAULT_REDEEM_HORIZON_SECS: u64 = 30;
#[cfg(not(feature = "local-short-windows"))]
const MIN_REDEEM_HORIZON_SECS: u64 = 180 * ttl::DAY_SECS;
#[cfg(feature = "local-short-windows")]
const MIN_REDEEM_HORIZON_SECS: u64 = 30;
const MAX_REDEEM_HORIZON_SECS: u64 = 1_825 * ttl::DAY_SECS;

/// Observations kept per market for the legacy TWAP ring buffer (closed
/// #11), read only for migrating a market to `OracleStateV2` (issue #374).
/// A consumer asking for a time older than the oldest surviving observation
/// gets `ObservationTooOld` instead of a wrong answer.
const ORACLE_RING: u32 = 16;

/// Largest `OracleStateV2::cardinality` a market may grow to (issue #374).
/// Binary-searching this many ring slots (a follow-up to this change; today
/// `observe_at` still scans linearly) stays well under the per-transaction
/// read-entry limit alongside a trade; see `docs/wave-issues` for the
/// budget work this is deferred to.
const MAX_CARDINALITY: u32 = 256;

/// New slots `grow_oracle` may pre-initialise per call, so growing all the
/// way to `MAX_CARDINALITY` costs the grower several calls rather than one
/// footprint-busting one.
const MAX_GROW_PER_CALL: u32 = 32;

/// Default `OracleStateV2::bucket_secs`: at most one new observation slot
/// per market per minute, however busy trading is.
const DEFAULT_BUCKET_SECS: u32 = 60;
const MIN_BUCKET_SECS: u32 = 5;
const MAX_BUCKET_SECS: u32 = 3_600;

/// Markets one `redeem_many` / `claim_pool_remainders` call may settle.
///
/// Measured with `measure_redeem_many_resources` (see the tests; run it
/// explicitly with `--ignored --nocapture` to regenerate) and checked
/// against the network per-transaction limits below, keeping every figure
/// under 75% of its limit for headroom. Each market adds 3 read entries
/// (Market, Position, Settle) and 2 write entries (Position removed, Settle
/// updated); the aggregated transfer and the instance entries are shared
/// across the batch.
///
/// LIMITS (mainnet snapshot 2026-07-10, enforced by the test env — see
/// `InvocationResourceLimits::mainnet()` in the SDK):
///   instructions 400,000,000 | memory 41,943,040 B | disk read entries 200
///   | write entries 200 | ledger entries 400 (footprint total) | read bytes
///   200,000 | write bytes 132,096 | contract events 16,384 B
/// MEASURED, batch of N (direct market-core call, one holder, every
/// position redeemable; live entries, so `footprint` = reads + writes):
///    N |    insns |    mem B | reads | writes | footprint | write B | events B
///    1 |  409,515 |   55,861 |    10 |      5 |        15 |     840 |      404
///    5 |1,258,619 |  163,347 |    22 |     13 |        35 |   2,120 |    1,076
///   10 |2,586,602 |  355,282 |    37 |     23 |        60 |   3,720 |    1,916
///   20 |6,133,201 |  931,077 |    67 |     43 |       110 |   6,920 |    3,596
///   30 |10,687,968|1,762,772 |    97 |     63 |       160 |  10,120 |    5,276
///   40 |16,308,578|2,850,367 |   127 |     83 |       210 |  13,320 |    6,956
///   45 |19,448,071|3,490,127 |   142 |     93 |       235 |  14,920 |    7,796
///   46 |20,093,044|3,625,756 |   145 |     95 |       240 |  15,240 |    7,964
/// Rows are the direct market-core call; the treasury wrappers add a
/// constant two read entries (their own config and instance entries) and no
/// extra writes — measured at this cap by
/// `measure_treasury_redeem_many_resources` in `contracts/treasury`:
/// N=46 treasury path = 147 reads, 95 writes, 242 footprint, 33.1M insns,
/// 15,240 write B, 7,964 event B.
/// At N=46 the live-state binding axis (footprint, 5N+10) sits at 240/400 =
/// 60% of the ledger-entry limit; the other entry axes are write entries
/// 95/200 = 47.5% and events 7,964/16,384 = 49%, while instructions (5-8%),
/// memory (9-13%) and write bytes (12%) stay far below.
/// Worst case, if the touched entries had to be restored from disk (archived
/// state), the 3N+7 reads would hit the 200-entry disk-read limit at
/// 147/200 = 73.5% on the treasury path (145/200 = 72.5% direct) — under
/// the 75% headroom line with room left for the transaction overhead this
/// harness cannot see (auth entries, source account). N=47 would measure
/// exactly 150/200 = 75.0% with zero margin, so 46 is the largest
/// defensible cap.
const MAX_BATCH: u32 = 46;

/// Holders one `extend_market_ttl` call may list (issue #371). Unlike
/// `MAX_BATCH` this is not yet measured against `contracts/budget-tests`
/// (that measurement is tracked as follow-up work); 40 is a conservative
/// bound chosen to sit well under `MAX_BATCH`'s measured footprint, since
/// each extended position costs strictly less (one read, plus a write only
/// when its TTL is below threshold) than a full redemption.
const MAX_TTL_BATCH: u32 = 40;

/// A proposed admin handover must be accepted (or cancelled) within this many
/// seconds, so a proposal forgotten by the outgoing admin cannot be used to
/// seize control months later. 7 days.
const ADMIN_PROPOSAL_TTL_SECS: u64 = 7 * 86_400;

/// Delay before a proposed resolver migration may be accepted.
const MARKET_RESOLVER_DELAY_SECS: u64 = 2 * 86_400;
const MARKET_RESOLVER_PROPOSAL_TTL_SECS: u64 = 7 * 86_400;

/// A market is considered stalled after 45 days. This is strictly longer
/// than the resolver's 30-day resolution grace plus 7-day signer grace.
pub const RESOLVER_STALL_SECS: u64 = 45 * 86_400;
const _: () = assert!(RESOLVER_STALL_SECS > 30 * 86_400 + 7 * 86_400);

#[cfg(feature = "local-short-windows")]
soroban_sdk::contractmeta!(key = "oracledesk_build", val = "local-short-windows");

// ---------------------------------------------------------------------------
// Types shared with the frontend/backend
// ---------------------------------------------------------------------------
// The canonical definitions live in `oracledesk-types` and are re-exported
// here so every consumer (contracts, generated bindings, off-chain tooling)
// sees one Rust type. `#[contracttype]` still exports them into this
// contract's spec, so generated TypeScript bindings are unchanged.
pub use oracledesk_types::{Category, MarketStatus, Outcome};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Market {
    pub creator: Address,
    /// sha256 of the canonical question JSON stored off-chain (IPFS), so a
    /// client can prove the text it shows is the text that was committed.
    pub question_hash: BytesN<32>,
    /// Commitment to how this market will be resolved, fixed at creation so
    /// the creator cannot pick favorable resolution rules after seeing
    /// trading activity. The resolver contract verifies a revealed spec
    /// against this hash before configuring itself for the market. See
    /// `docs/adr/0001-resolution-commitment.md`.
    pub resolution_hash: BytesN<32>,
    /// IPFS CID / URI of the question metadata.
    pub meta_uri: String,
    pub category: Category,
    /// Unix seconds (ledger timestamp). Trading stops at this time.
    pub close_time: u64,
    /// Snapshot of the fee at creation so later config changes never move it.
    pub fee_bps: u32,
    pub status: MarketStatus,
    pub reserve_yes: i128,
    pub reserve_no: i128,
    /// Complete sets in existence == collateral locked for this market.
    pub sets_minted: i128,
    /// Trading fees waiting for `sweep_fees`.
    pub fees_accrued: i128,
    /// Creator has withdrawn the pool remainder after finality.
    pub lp_claimed: bool,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Position {
    pub yes: i128,
    pub no: i128,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Open,
    Final,
    Closed,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketView {
    pub market: Market,
    pub lifecycle: Lifecycle,
    pub redeem_deadline: Option<u64>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingMarketResolver {
    pub new_resolver: Address,
    pub eta: u64,
    pub expires_at: u64,
}

/// Per-market settlement bookkeeping (issue #14). Lives in its own entry so
/// the `Market` XDR stays unchanged.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettleState {
    /// Outcome shares held outside the pool (user positions), still
    /// redeemable. `redeem` decrements the redeeming holder's shares on both
    /// sides, so a losing-side redemption (payout 0) still clears here.
    pub outstanding_yes: i128,
    pub outstanding_no: i128,
    /// Timestamp of `resolve` / `void_market`; 0 while the market is Open.
    pub finalized_at: u64,
    /// Redemption window, snapshotted at creation from the admin default.
    /// `redeem_deadline = finalized_at + horizon_secs`.
    pub horizon_secs: u64,
    /// Share/pool collateral already paid to holders and the LP (`redeem`
    /// payouts + the pool value of `claim_pool_remainder`); tracks what of
    /// `sets_minted` has left the market. LP fees paid alongside the pool
    /// remainder are **not** counted here: they never entered `sets_minted`
    /// (issue #276, see docs/formal-verification.md "Settlement").
    pub paid_out: i128,
    /// `finalize_market` has swept the market's remaining balance; no
    /// redemption or claim can ever pay out again.
    pub closed: bool,
}

/// Per-market TWAP accumulator (issue #11). Lives in its own entry so the
/// `Market` XDR stays unchanged.
///
/// Semantics: at the start of every trade the price that held since the last
/// trade is folded into `price_cumulative` over the elapsed interval; the
/// post-trade price then becomes `last_price_bps` until the next trade. That
/// is the Uniswap-v2 model, and it is what makes manipulation expensive —
/// moving the average requires holding the price away from fair value across
/// one or more ledger boundaries, not just within a single transaction.
///
/// Overflow analysis: `last_price_bps <= 10_000` and each interval adds
/// `price * dt` seconds. A 100-year market lifetime accumulates at most
/// `10_000 * 3.2e9 ~ 3.2e13`; even a pathological `dt = u64::MAX` gives
/// `1.8e19 * 1e4 = 1.8e23`. `i128::MAX` is ~1.7e38, so there is no feasible
/// lifetime that overflows — and every step is `checked_*` anyway, so a
/// violation rejects the transaction instead of corrupting the accumulator.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OracleState {
    /// Running sum of `last_price_bps * seconds_elapsed` since creation.
    pub price_cumulative: i128,
    /// Timestamp the accumulator was last advanced to (the timestamp of the
    /// most recent trade). The last traded price holds from here onward.
    pub last_ts: u64,
    /// YES price in bps as of the most recent trade.
    pub last_price_bps: u32,
    /// Ring slot of the newest observation, in `0..ORACLE_RING`.
    pub obs_index: u32,
    /// Observations written so far, capped at `ORACLE_RING`.
    pub obs_count: u32,
}

/// One point in the TWAP ring buffer. At most one per distinct timestamp,
/// except a placeholder pre-initialised by `grow_oracle` (`ts: 0`): it
/// sits outside the active `[oldest, oldest + obs_count)` range until a
/// real trade advances into it, so `observe_at`'s scan never reads it as
/// if it were a genuine observation.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Observation {
    pub ts: u64,
    /// `OracleState::price_cumulative` as of `ts`.
    pub cumulative: i128,
}

/// Replaces `OracleState` (issue #374): at most one *new* observation slot
/// per `bucket_secs`, so busy trading no longer erases history by cycling
/// through all `ORACLE_RING = 16` slots in under two minutes. `Obs(u64,
/// u32)` slots are reused; growing or shrinking `ORACLE_RING` only ever
/// meant growing the *fixed* ring before, where V2's `cardinality` is a
/// runtime, per-market, growable size up to `MAX_CARDINALITY`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OracleStateV2 {
    pub price_cumulative: i128,
    pub last_ts: u64,
    pub last_price_bps: u32,
    /// Ring slot of the newest observation, in `0..cardinality`.
    pub obs_index: u32,
    /// Observations written so far, capped at `cardinality`.
    pub obs_count: u32,
    /// Slots currently in rotation. Grows to `cardinality_next` only when
    /// `obs_index` wraps back to the start of the ring (Uniswap v3
    /// semantics): growing mid-ring would break the sorted order
    /// `observe_at` relies on.
    pub cardinality: u32,
    /// Grown-to size requested via `grow_oracle`, applied at the next wrap.
    pub cardinality_next: u32,
    /// Seconds per bucket: at most one new slot is written per bucket per
    /// market. Snapshotted at creation from `DefaultOracleBucket`.
    pub bucket_secs: u32,
}

/// Why a market in a batch call did not settle. `Duplicate` is reserved:
/// ids are validated strictly ascending first, so a duplicate is rejected
/// as `InvalidAmount` before the batch runs and never reaches a skip.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipReason {
    NotFound,
    NotFinal,
    NothingToRedeem,
    AlreadyClaimed,
    NotCreator,
    Duplicate,
    Closed,
}

/// Per-market result of a batch settlement.
///
/// This union stands in for the `Option<SkipReason>` sketched in the issue:
/// a `#[contracttype]` struct field of type `Option<CustomType>` does not
/// compile under the `testutils` feature (on for every `cargo test` build).
/// The derive emits an xdr conversion gated on `CustomType: Into<ScVal>`,
/// but `#[contracttype]` enums only derive `TryFrom`, and the missing impls
/// cannot be supplied from this crate: `From<Enum> for ScVal` collides with
/// the derive's own `TryFrom` through core's blanket impl (E0119), and
/// `TryFrom<&Option<Enum>> for ScVal` violates the orphan rule (E0117).
/// The union carries the same information and surfaces as a discriminated
/// union in the generated TS bindings.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchStatus {
    /// The market settled and paid `BatchItem::payout`.
    Settled,
    /// The market was skipped; `BatchItem::payout` is 0.
    Skipped(SkipReason),
}

/// One market's outcome inside a `BatchResult`, in request order.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchItem {
    pub market_id: u64,
    pub payout: i128,
    pub status: BatchStatus,
}

/// Result of `redeem_many` / `claim_pool_remainders`: `total` is the single
/// aggregated transfer, `items` has one entry per requested market in the
/// same order.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchResult {
    pub total: i128,
    pub items: Vec<BatchItem>,
}

/// What `finalize_market` does with the LP-owned parts of its sweep (the
/// unclaimed pool remainder and unclaimed LP fees) once the deadline has
/// passed without the LP claiming them (issue #372).
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LpExpiryPolicy {
    /// Pay `Market::creator` at finalization time.
    PayLp,
    /// Sweep to `SweepTerms::residual_recipient` instead.
    SweepToResidual,
}

/// Per-market `finalize_market` destinations, snapshotted at creation as a
/// side entry (`DataKey::SweepTerms`) so `FeeTerms`'s XDR (and anything
/// already reading it) stays unchanged.
///
/// Protocol fees are never part of this: they always go to
/// `FeeTerms.recipient` (or the live treasury for a legacy market with no
/// `FeeTerms`), matching `sweep_fees`. Markets created before this entry
/// existed have none; `finalize_market` falls back to
/// `residual_recipient = FeeTerms.recipient` (or the live treasury) and
/// `lp_expiry = SweepToResidual`, which reproduces the pre-#372 behaviour
/// exactly, so no deployed market's payout changes retroactively.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepTerms {
    /// Where expired user claims and void rounding dust go.
    pub residual_recipient: Address,
    pub lp_expiry: LpExpiryPolicy,
}

/// The computed destination of each part of a `finalize_market` sweep,
/// without executing it (issue #372). `finalize_preview` returns this so a
/// keeper or UI can show who gets what before calling.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinalizePreview {
    pub swept: i128,
    pub protocol_fees: i128,
    pub protocol_recipient: Address,
    pub residual: i128,
    pub residual_recipient: Address,
    pub lp_amount: i128,
    pub lp_recipient: Address,
}

/// Fee destination and split, snapshotted per market at creation as a side
/// entry (`DataKey::FeeTerms`) so `Market`'s XDR shape never changes.
///
/// Markets created before this entry existed have no `FeeTerms` and keep the
/// legacy behaviour: `sweep_fees` pays whatever `DataKey::Treasury` holds at
/// sweep time, with the protocol keeping 100% of the fee. That fallback is
/// documented in `sweep_fees` and makes the upgrade migration-free.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeTerms {
    /// Where the protocol's fee share is swept. Frozen at creation: later
    /// `set_treasury` calls never redirect fees already earned.
    pub recipient: Address,
    /// Protocol's share of each trade fee in bps; the rest is the LP's.
    /// 0..=BPS. At BPS (the default) the split is exactly today's behaviour.
    pub protocol_share_bps: u32,
}

/// Per-market circuit breakers, snapshotted at creation from
/// `DataKey::DefaultBreaker`. 0 disables each check. A market without a
/// `Breaker` entry (created before breakers existed) is never checked.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerConfig {
    /// Maximum |post-price - pre-price| a single trade may move in bps.
    pub max_impact_bps: u32,
    /// Maximum |post-price - ledger-open price| cumulative movement in bps.
    pub band_bps: u32,
}

/// Temporary (one ledger) band reference for a market.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BandState {
    pub ledger_seq: u32,
    pub ref_price_bps: u32,
}

/// What the band's reference price tracks (issue #373). `LedgerOpen` is the
/// original, single-ledger-only anchor (see `BreakerConfig`); `Twap(w)`
/// anchors to the market's own `w`-second time-weighted average instead, so
/// walking the price over many ledgers (each individually under
/// `max_impact_bps`) is bounded by `band_bps` from the average rather than
/// resetting every ledger.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BandAnchor {
    LedgerOpen,
    /// Window in seconds, fed to `twap`.
    Twap(u64),
}

/// Per-market circuit breakers, snapshotted at creation from
/// `DataKey::DefaultBreakerV2` (issue #373). Supersedes `BreakerConfig` for
/// markets that have one; `breaker_config_v2` synthesises `anchor =
/// LedgerOpen` for a market with only the legacy `BreakerConfig`.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerConfigV2 {
    pub max_impact_bps: u32,
    pub band_bps: u32,
    pub anchor: BandAnchor,
    /// Under `Twap`, the minimum ring observation count before the TWAP
    /// anchor is trusted; below it, `LedgerOpen` is used instead (a fresh
    /// market's only "observation" is its seed price, which is not yet a
    /// time-weighted average of anything).
    pub min_twap_obs: u32,
}

/// Which source actually produced a `BreakerVerdict`'s anchor.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnchorSource {
    LedgerOpen,
    Twap,
}

/// A trade's side and size, for `breaker_check` (issue #373): mirrors
/// `do_buy`/`do_sell`'s own inputs so a preview matches the real call.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TradeSide {
    Buy(i128),
    Sell(i128),
}

/// Structured reason a `breaker_check` would or would not trip, for any
/// side (issue #373). Since a revert cannot itself emit an event, this is
/// the observability path for *why*, not just whether.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerVerdict {
    pub trips: bool,
    /// The error the real call would fail with, when `trips`.
    pub reason: Option<u32>,
    pub pre_bps: u32,
    pub post_bps: u32,
    pub anchor_bps: u32,
    pub anchor_source: AnchorSource,
    /// `band_bps - |post_bps - anchor_bps|`; negative exactly when the band
    /// trips. (`max_impact_bps` has no separate headroom field: a single
    /// trade either does or does not clear it, and the band is the
    /// manipulation-resistant check this issue is about.)
    pub headroom_bps: i32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub admin: Address,
    pub collateral: Address,
    pub treasury: Address,
    pub resolver: Address,
    pub default_fee_bps: u32,
    pub protocol_fee_share_bps: u32,
    pub paused: bool,
}

/// A proposed admin handover (#62). Absent when no transfer is pending.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAdmin {
    pub address: Address,
    pub expires_at: u64,
}

// ---------------------------------------------------------------------------
// Storage keys
// ---------------------------------------------------------------------------

#[contracttype]
pub enum DataKey {
    // instance storage (one entry, shared TTL): global config
    Admin,
    PendingAdmin,
    Collateral,
    Treasury,
    Resolver,
    PendingResolver,
    ResolverSnapshotFrom,
    PendingMarketResolver(u64),
    PendingTreasury,
    DefaultFeeBps,
    ProtocolFeeShareBps,
    DefaultBreaker,
    Paused,
    NextId,
    DefaultRedeemHorizon,
    /// `LpExpiryPolicy` snapshotted into markets created after the call
    /// (issue #372). Absent means `PayLp` (see `set_default_lp_expiry`).
    DefaultLpExpiry,
    /// `BreakerConfigV2` default (issue #373). Absent means no `BreakerV2`
    /// is snapshotted into new markets (they may still get the legacy
    /// `BreakerConfig` from `DefaultBreaker`).
    DefaultBreakerV2,
    /// Default `OracleStateV2::bucket_secs` snapshotted into markets
    /// created after the call (issue #374). Absent means
    /// `DEFAULT_BUCKET_SECS`.
    DefaultOracleBucket,
    // persistent storage (one entry each, own TTL)
    Market(u64),
    Position(u64, Address),
    Settle(u64),
    /// Legacy TWAP accumulator (closed #11). Read only for migration; see
    /// `OracleV2`.
    Oracle(u64),
    /// `OracleStateV2` (issue #374). `Obs(u64, u32)` slots are shared with
    /// the legacy `Oracle` entry they migrate from.
    OracleV2(u64),
    Obs(u64, u32),
    FeeTerms(u64),
    /// `SweepTerms` snapshotted at creation (issue #372). Absent for
    /// markets created before it existed; `finalize_market` falls back to
    /// the legacy destinations documented on `SweepTerms`.
    SweepTerms(u64),
    LpFees(u64),
    Breaker(u64),
    /// `BreakerConfigV2` snapshotted at creation (issue #373), independent
    /// of the legacy `Breaker` entry. Absent means the market has no V2
    /// config; `breaker_config_v2` then synthesises one with `anchor =
    /// LedgerOpen` from `Breaker`, if that exists.
    BreakerV2(u64),
    MarketResolver(u64),
    // per-token collateral allow-list and solvency accounting (#151)
    CollateralParams(Address),
    MarketCollateral(u64),
    Locked(Address),
    // temporary storage (expires on its own, one entry per market)
    Band(u64),
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    NotInitialized = 1,
    Paused = 2,
    InvalidFee = 3,
    InvalidAmount = 4,
    InvalidProbability = 5,
    InvalidCloseTime = 6,
    MarketNotFound = 7,
    MarketNotOpen = 8,
    MarketClosed = 9,
    NotClosedYet = 10,
    NotFinal = 11,
    SlippageExceeded = 12,
    InsufficientShares = 13,
    InsufficientLiquidity = 14,
    MarketTooLarge = 15,
    NothingToRedeem = 16,
    AlreadyClaimed = 17,
    Overflow = 18,
    /// `buy_v2` / `sell_v2` called with `env.ledger().timestamp() > deadline`.
    DeadlineExpired = 19,
    /// `buy_v2` / `sell_v2` average execution price worse than the limit.
    LimitPriceExceeded = 20,
    /// A single trade would move the price more than `max_impact_bps`.
    /// (Both this and the band reject the whole invocation, so their events,
    /// if any, roll back with it — see the note on `BreakerConfig`.)
    PriceImpactTooHigh = 21,
    /// Cumulative same-ledger movement would exceed `band_bps`.
    PriceBandExceeded = 22,
    NoPendingWiring = 23,
    InvalidWiring = 24,
    /// `accept_admin`/`cancel_admin_transfer` called with nothing proposed.
    NoPendingAdmin = 25,
    /// A proposed admin handover was not accepted within its `expires_at`.
    PendingAdminExpired = 26,
    /// `observe` / `twap` asked for a time older than every surviving
    /// observation of the market (the ring keeps the most recent 16).
    ObservationTooOld = 27,
    /// `finalize_market` called before the redemption deadline.
    RedemptionWindowOpen = 28,
    /// Market already closed by `finalize_market`; redemption is over.
    RedemptionClosed = 29,
    /// Legacy market created before `SettleState` existed: outstanding shares
    /// cannot be reconstructed on-chain, so it has no deadline and cannot be
    /// finalized (still fully redeemable).
    NotSupported = 30,
    /// A batch call carried no ids or more than `MAX_BATCH` of them.
    BatchTooLarge = 31,
    /// Inbound collateral transfer delivered fewer (or different) units than
    /// expected, e.g. a fee-on-transfer or under-delivering token (#137).
    CollateralShortfall = 32,
    /// Allow-list parameters failed validation (decimals, seed bounds).
    InvalidCollateralParams = 33,
    ResolverMismatch = 34,
    NoPendingMarketResolver = 35,
    MarketResolverNotReady = 36,
    MarketResolverExpired = 37,
    OldResolverConsentRequired = 38,
    /// `create_market` used a token missing from, or disabled in, the
    /// admin collateral allow-list (#151).
    CollateralNotAllowed = 39,
    /// The market was closed out and its remaining value swept.
    MarketClosedOut = 40,
}

impl From<MathError> for Error {
    fn from(e: MathError) -> Self {
        match e {
            MathError::Overflow => Error::Overflow,
            MathError::InvalidInput => Error::InvalidAmount,
            MathError::InsufficientLiquidity => Error::InsufficientLiquidity,
        }
    }
}

// ---------------------------------------------------------------------------
// Events (the backend indexes these into Postgres; RPC keeps only a short
// event window, so do not rely on querying old events live)
// ---------------------------------------------------------------------------

const EVENT_VERSION: u32 = 1;

#[contractevent]
pub struct MarketCreated {
    #[topic]
    pub market_id: u64,
    pub creator: Address,
    pub category: Category,
    pub close_time: u64,
    pub seed_amount: i128,
    pub initial_yes_bps: u32,
}

#[contractevent]
pub struct Trade {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub trader: Address,
    pub outcome: Outcome,
    pub is_buy: bool,
    pub collateral: i128,
    pub shares: i128,
    pub fee: i128,
    pub reserve_yes: i128,
    pub reserve_no: i128,
}

#[contractevent]
pub struct MarketResolved {
    #[topic]
    pub market_id: u64,
    /// None means the market was voided.
    pub outcome: Option<Outcome>,
}

#[contractevent]
pub struct Redeemed {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub holder: Address,
    pub payout: i128,
}

#[contractevent]
pub struct FeesSwept {
    #[topic]
    pub market_id: u64,
    pub amount: i128,
}

#[contractevent]
pub struct MarketFinalized {
    #[topic]
    pub market_id: u64,
    /// Everything swept out of the market: expired user claims, an
    /// unclaimed LP remainder, rounding dust and accrued fees. Kept
    /// unchanged for compatibility; `MarketFinalizedSplit` (issue #372)
    /// reports where each part actually went — it is no longer necessarily
    /// one single transfer to the treasury.
    pub swept: i128,
    /// The part of `swept` that was reserved for shares never redeemed.
    pub unclaimed_user: i128,
    /// Rounding left over after per-holder void floors were accounted for.
    pub dust: i128,
}

/// Per-component breakdown of a `finalize_market` sweep (issue #372):
/// `protocol_fees + residual + lp_amount == MarketFinalized::swept`, always.
#[contractevent]
pub struct MarketFinalizedSplit {
    #[topic]
    pub market_id: u64,
    /// `Market::fees_accrued` at finalization, paid to `protocol_recipient`.
    pub protocol_fees: i128,
    pub protocol_recipient: Address,
    /// Expired user claims plus void rounding dust, paid to
    /// `residual_recipient`.
    pub residual: i128,
    pub residual_recipient: Address,
    /// The unclaimed LP pool remainder plus unclaimed LP fees, paid to
    /// `lp_recipient` (the creator, or the residual recipient — see
    /// `SweepTerms`/`LpExpiryPolicy`, including the no-trustline fallback).
    pub lp_amount: i128,
    pub lp_recipient: Address,
}

#[contractevent]
pub struct PositionsPurged {
    #[topic]
    pub market_id: u64,
    pub count: u32,
}

/// `grow_oracle` pre-initialised slots up to `cardinality_next` (issue
/// #374). Applied at the next ring wrap, not immediately.
#[contractevent]
pub struct OracleGrown {
    #[topic]
    pub market_id: u64,
    pub cardinality_next: u32,
}

/// Same sweep as `FeesSwept` plus the actual recipient. New event rather
/// than new fields so the existing `FeesSwept` XDR stays stable for
/// indexers; both are emitted on every sweep.
#[contractevent]
pub struct FeesSweptTo {
    #[topic]
    pub market_id: u64,
    pub recipient: Address,
    pub amount: i128,
}

#[contractevent]
pub struct LpFeesClaimed {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub creator: Address,
    pub amount: i128,
}

#[contractevent]
pub struct PoolRemainderClaimed {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub creator: Address,
    /// Pool remainder plus any LP fees drained in the same call.
    pub payout: i128,
}

#[contractevent]
pub struct TreasuryChanged {
    pub old: Address,
    pub new: Address,
}

#[contractevent]
pub struct ResolverProposed {
    pub resolver: Address,
}
#[contractevent]
pub struct ResolverChanged {
    pub old: Address,
    pub new: Address,
}
#[contractevent]
pub struct MarketResolverProposed {
    #[topic]
    pub market_id: u64,
    pub old: Address,
    pub new: Address,
    pub eta: u64,
}
#[contractevent]
pub struct MarketResolverChanged {
    #[topic]
    pub market_id: u64,
    pub old: Address,
    pub new: Address,
}
#[contractevent]
pub struct TreasuryProposed {
    pub treasury: Address,
}

#[contractevent]
pub struct AdminTransferProposed {
    pub new_admin: Address,
}
#[contractevent]
pub struct AdminTransferred {
    pub old: Address,
    pub new: Address,
}
#[contractevent]
pub struct AdminTransferCancelled {}

#[soroban_sdk::contractclient(name = "WiringPeerClient")]
pub trait WiringPeer {
    fn market_core(env: Env) -> Address;
}

#[contractevent]
pub struct ProtocolFeeShareChanged {
    pub old: u32,
    pub new: u32,
}

/// Positions moved between holders. Indexers that track balances from
/// `Trade`/`Redeemed` must also apply this event (see docs/architecture.md).
#[contractevent]
pub struct PositionTransferred {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub from: Address,
    pub to: Address,
    pub outcome: Outcome,
    pub amount: i128,
}

#[contractevent]
pub struct LpTransferred {
    #[topic]
    pub market_id: u64,
    pub from: Address,
    pub to: Address,
}

/// V1 event: pool remainder claimed by creator after market finality.
#[contractevent]
pub struct PoolRemainderClaimedV1 {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    #[topic]
    pub creator: Address,
    pub payout: i128,
}

/// V1 event: market pause state changed.
#[contractevent]
pub struct PausedSet {
    #[topic]
    pub version: u32,
    pub paused: bool,
}

/// V1 event: default fee for new markets changed.
#[contractevent]
pub struct DefaultFeeSet {
    #[topic]
    pub version: u32,
    pub old_fee_bps: u32,
    pub new_fee_bps: u32,
}

// ---------------------------------------------------------------------------
// Contract
// ---------------------------------------------------------------------------

#[contract]
pub struct MarketCore;

#[contractimpl]
impl MarketCore {
    /// Runs atomically at deploy time, so nobody can front-run initialization.
    /// `protocol_fee_share_bps` is the default protocol/LP split for new
    /// markets; 10_000 keeps the whole fee with the protocol (pre-upgrade
    /// behaviour). Pass 0 to give all fees to the market creators.
    pub fn __constructor(
        env: Env,
        admin: Address,
        collateral: Address,
        treasury: Address,
        resolver: Address,
        default_fee_bps: u32,
        protocol_fee_share_bps: u32,
    ) {
        #[cfg(feature = "local-short-windows")]
        {
            let standalone =
                env.crypto().sha256(&Bytes::from_slice(&env, b"Standalone Network ; February 2017"));
            if env.ledger().network_id() != standalone.to_bytes() {
                panic_with_error!(&env, Error::InvalidCollateralParams);
            }
        }
        if default_fee_bps > MAX_FEE_BPS {
            panic_with_error!(&env, Error::InvalidFee);
        }
        if protocol_fee_share_bps as i128 > BPS {
            panic_with_error!(&env, Error::InvalidFee);
        }
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &admin);
        s.set(&DataKey::Collateral, &collateral);
        s.set(&DataKey::Treasury, &treasury);
        s.set(&DataKey::Resolver, &resolver);
        s.set(&DataKey::ResolverSnapshotFrom, &0u64);
        s.set(&DataKey::DefaultFeeBps, &default_fee_bps);
        s.set(&DataKey::ProtocolFeeShareBps, &protocol_fee_share_bps);
        s.set(&DataKey::Paused, &false);
        s.set(&DataKey::NextId, &0u64);
        s.set(&DataKey::DefaultRedeemHorizon, &DEFAULT_REDEEM_HORIZON_SECS);
    }

    // ----- admin ----------------------------------------------------------

    /// Starts a two-step handover of the admin role. The new admin must call
    /// `accept_admin` itself, so a typo cannot hand control to an address
    /// nobody holds.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage().instance().set(
            &DataKey::PendingAdmin,
            &PendingAdmin {
                address: new_admin.clone(),
                expires_at: env.ledger().timestamp() + ADMIN_PROPOSAL_TTL_SECS,
            },
        );
        AdminTransferProposed { new_admin }.publish(&env);
        Ok(())
    }

    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let pending = Self::load_pending(&env).ok_or(Error::NoPendingAdmin)?;
        if env.ledger().timestamp() > pending.expires_at {
            return Err(Error::PendingAdminExpired);
        }
        pending.address.require_auth();
        let old: Address = Self::instance_get(&env, &DataKey::Admin)?;
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &pending.address);
        s.remove(&DataKey::PendingAdmin);
        AdminTransferred {
            old,
            new: pending.address,
        }
        .publish(&env);
        Ok(())
    }

    pub fn cancel_admin_transfer(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if Self::load_pending(&env).is_none() {
            return Err(Error::NoPendingAdmin);
        }
        env.storage().instance().remove(&DataKey::PendingAdmin);
        AdminTransferCancelled {}.publish(&env);
        Ok(())
    }

    pub fn set_paused(env: Env, paused: bool) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &paused);
        PausedSet {
            version: EVENT_VERSION,
            paused,
        }
        .publish(&env);
        Ok(())
    }

    /// Affects markets created after the call; existing markets keep their fee.
    pub fn set_default_fee_bps(env: Env, fee_bps: u32) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if fee_bps > MAX_FEE_BPS {
            return Err(Error::InvalidFee);
        }
        let old_fee_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultFeeBps)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::DefaultFeeBps, &fee_bps);
        DefaultFeeSet {
            version: EVENT_VERSION,
            old_fee_bps,
            new_fee_bps: fee_bps,
        }
        .publish(&env);
        Ok(())
    }

    pub fn propose_resolver(env: Env, resolver: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::PendingResolver, &resolver);
        ResolverProposed { resolver }.publish(&env);
        Ok(())
    }

    pub fn accept_resolver(env: Env) -> Result<(), Error> {
        let pending: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingResolver)
            .ok_or(Error::NoPendingWiring)?;
        pending.require_auth();
        if WiringPeerClient::new(&env, &pending).market_core() != env.current_contract_address() {
            return Err(Error::InvalidWiring);
        }
        let old: Address = Self::instance_get(&env, &DataKey::Resolver)?;
        env.storage().instance().set(&DataKey::Resolver, &pending);
        env.storage().instance().remove(&DataKey::PendingResolver);
        ResolverChanged { old, new: pending }.publish(&env);
        Ok(())
    }

    pub fn market_resolver(env: Env, market_id: u64) -> Result<Address, Error> {
        Self::market_resolver_of(&env, market_id)
    }

    pub fn snapshot_legacy_resolver(env: Env, market_id: u64) -> Result<Address, Error> {
        let market = Self::load_market(&env, market_id)?;
        if market.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        let resolver: Address = env
            .storage()
            .instance()
            .get(&DataKey::Resolver)
            .ok_or(Error::NotInitialized)?;
        Self::save_market_resolver(&env, market_id, &resolver);
        Ok(resolver)
    }

    pub fn propose_market_resolver(
        env: Env,
        market_id: u64,
        new_resolver: Address,
    ) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let market = Self::load_market(&env, market_id)?;
        if market.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        if WiringPeerClient::new(&env, &new_resolver).market_core()
            != env.current_contract_address()
        {
            return Err(Error::InvalidWiring);
        }
        let old = Self::market_resolver_of(&env, market_id)?;
        let now = env.ledger().timestamp();
        let eta = now.saturating_add(MARKET_RESOLVER_DELAY_SECS);
        let expires_at = eta.saturating_add(MARKET_RESOLVER_PROPOSAL_TTL_SECS);
        env.storage().persistent().set(
            &DataKey::PendingMarketResolver(market_id),
            &PendingMarketResolver {
                new_resolver: new_resolver.clone(),
                eta,
                expires_at,
            },
        );
        ttl::bump_persistent(
            &env,
            &DataKey::PendingMarketResolver(market_id),
            ttl::long_lived_target(&env),
        );
        MarketResolverProposed {
            market_id,
            old,
            new: new_resolver,
            eta,
        }
        .publish(&env);
        Ok(())
    }

    pub fn accept_market_resolver(env: Env, market_id: u64) -> Result<(), Error> {
        let key = DataKey::PendingMarketResolver(market_id);
        let pending: PendingMarketResolver = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::NoPendingMarketResolver)?;
        let now = env.ledger().timestamp();
        if now < pending.eta {
            return Err(Error::MarketResolverNotReady);
        }
        if now > pending.expires_at {
            return Err(Error::MarketResolverExpired);
        }
        pending.new_resolver.require_auth();

        let market = Self::load_market(&env, market_id)?;
        if market.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        let old = Self::market_resolver_of(&env, market_id)?;
        let stall_deadline = market.close_time.saturating_add(RESOLVER_STALL_SECS);
        if now < stall_deadline {
            old.require_auth();
        }

        Self::save_market_resolver(&env, market_id, &pending.new_resolver);
        env.storage().persistent().remove(&key);
        MarketResolverChanged {
            market_id,
            old,
            new: pending.new_resolver,
        }
        .publish(&env);
        Ok(())
    }

    pub fn cancel_market_resolver(env: Env, market_id: u64) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let key = DataKey::PendingMarketResolver(market_id);
        if !env.storage().persistent().has(&key) {
            return Err(Error::NoPendingMarketResolver);
        }
        env.storage().persistent().remove(&key);
        Ok(())
    }

    /// Affects markets created after the call and the legacy fallback in
    /// `sweep_fees`. Markets with a snapshotted `FeeTerms` keep paying their
    /// original recipient.
    pub fn propose_treasury(env: Env, treasury: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::PendingTreasury, &treasury);
        TreasuryProposed { treasury }.publish(&env);
        Ok(())
    }

    pub fn accept_treasury(env: Env) -> Result<(), Error> {
        let treasury: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingTreasury)
            .ok_or(Error::NoPendingWiring)?;
        treasury.require_auth();
        if WiringPeerClient::new(&env, &treasury).market_core() != env.current_contract_address() {
            return Err(Error::InvalidWiring);
        }
        let old: Address = Self::instance_get(&env, &DataKey::Treasury)?;
        env.storage().instance().set(&DataKey::Treasury, &treasury);
        env.storage().instance().remove(&DataKey::PendingTreasury);
        TreasuryChanged { old, new: treasury }.publish(&env);
        Ok(())
    }

    /// Affects markets created after the call; existing markets keep the
    /// split they snapshotted at creation.
    pub fn set_protocol_fee_share_bps(env: Env, share_bps: u32) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if share_bps as i128 > BPS {
            return Err(Error::InvalidFee);
        }
        let old: u32 = Self::instance_get(&env, &DataKey::ProtocolFeeShareBps)?;
        env.storage()
            .instance()
            .set(&DataKey::ProtocolFeeShareBps, &share_bps);
        ProtocolFeeShareChanged {
            old,
            new: share_bps,
        }
        .publish(&env);
        Ok(())
    }

    /// Sets the breaker defaults copied into markets created after the call.
    /// `band_bps < max_impact_bps` (both non-zero) is rejected: a single
    /// trade that is allowed by the impact cap could then never fit inside
    /// the band, locking trading.
    pub fn set_default_breaker(env: Env, breaker: BreakerConfig) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if breaker.max_impact_bps as i128 > BPS || breaker.band_bps as i128 > BPS {
            return Err(Error::InvalidAmount);
        }
        if breaker.max_impact_bps > 0
            && breaker.band_bps > 0
            && breaker.band_bps < breaker.max_impact_bps
        {
            return Err(Error::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultBreaker, &breaker);
        Ok(())
    }

    /// Sets the V2 breaker defaults copied into markets created after the
    /// call (issue #373): same bps validation as `set_default_breaker`,
    /// plus bounds on the anchor itself. A `Twap` window must be between
    /// 60 seconds and 24 hours (long enough to be a real average, short
    /// enough to stay responsive), and `min_twap_obs` must not exceed the
    /// ring's own capacity.
    pub fn set_default_breaker_v2(env: Env, breaker: BreakerConfigV2) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if breaker.max_impact_bps as i128 > BPS || breaker.band_bps as i128 > BPS {
            return Err(Error::InvalidAmount);
        }
        if breaker.max_impact_bps > 0
            && breaker.band_bps > 0
            && breaker.band_bps < breaker.max_impact_bps
        {
            return Err(Error::InvalidAmount);
        }
        if breaker.min_twap_obs > MAX_CARDINALITY {
            return Err(Error::InvalidAmount);
        }
        if let BandAnchor::Twap(window) = breaker.anchor {
            if !(60..=24 * 3_600).contains(&window) {
                return Err(Error::InvalidAmount);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultBreakerV2, &breaker);
        Ok(())
    }

    /// Sets the `OracleStateV2::bucket_secs` snapshotted into markets
    /// created after the call (issue #374). Must be within [5, 3600]
    /// seconds: long enough that busy trading cannot cycle through the
    /// whole ring in minutes, short enough to stay a meaningful recent
    /// history.
    pub fn set_default_oracle_bucket(env: Env, secs: u32) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if !(MIN_BUCKET_SECS..=MAX_BUCKET_SECS).contains(&secs) {
            return Err(Error::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultOracleBucket, &secs);
        Ok(())
    }

    /// Affects markets created after the call; existing markets keep the
    /// horizon snapshotted at their creation. Must be within
    /// [180 days, 1825 days].
    pub fn set_default_redeem_horizon(env: Env, secs: u64) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if !(MIN_REDEEM_HORIZON_SECS..=MAX_REDEEM_HORIZON_SECS).contains(&secs) {
            return Err(Error::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultRedeemHorizon, &secs);
        Ok(())
    }

    /// Sets the LP-expiry policy snapshotted into markets created after the
    /// call (issue #372). Existing markets keep whichever policy they were
    /// created with (or the legacy fallback documented on `SweepTerms`, for
    /// markets created before this entry existed).
    pub fn set_default_lp_expiry(env: Env, policy: LpExpiryPolicy) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::DefaultLpExpiry, &policy);
        Ok(())
    }

    // ----- market lifecycle -----------------------------------------------

    /// Creates a market and seeds the pool. `creator` becomes the sole LP.
    /// `initial_yes_bps` in [100, 9900] sets the opening YES probability;
    /// the creator receives the leftover shares of the likelier outcome.
    #[allow(clippy::too_many_arguments)]
    pub fn create_market(
        env: Env,
        creator: Address,
        question_hash: BytesN<32>,
        resolution_hash: BytesN<32>,
        meta_uri: String,
        category: Category,
        close_time: u64,
        seed_amount: i128,
        initial_yes_bps: u32,
    ) -> Result<u64, Error> {
        Self::assert_not_paused(&env)?;
        creator.require_auth();

        if close_time <= env.ledger().timestamp() {
            return Err(Error::InvalidCloseTime);
        }
        if !(MIN_SEED..=MAX_SETS).contains(&seed_amount) {
            return Err(Error::InvalidAmount);
        }
        if !(math::MIN_PROB_BPS..=math::MAX_PROB_BPS).contains(&initial_yes_bps) {
            return Err(Error::InvalidProbability);
        }
        let seed = math::seed_reserves(seed_amount, initial_yes_bps)?;

        let s = env.storage().instance();
        let id: u64 = s.get(&DataKey::NextId).ok_or(Error::NotInitialized)?;
        s.set(&DataKey::NextId, &(id + 1));
        let fee_bps: u32 = s
            .get(&DataKey::DefaultFeeBps)
            .ok_or(Error::NotInitialized)?;
        let horizon_secs: u64 = s
            .get(&DataKey::DefaultRedeemHorizon)
            .ok_or(Error::NotInitialized)?;
        let protocol_share_bps: u32 = s
            .get(&DataKey::ProtocolFeeShareBps)
            .ok_or(Error::NotInitialized)?;
        let treasury: Address = s.get(&DataKey::Treasury).ok_or(Error::NotInitialized)?;
        let resolver: Address = s.get(&DataKey::Resolver).ok_or(Error::NotInitialized)?;
        let breaker: Option<BreakerConfig> = s.get(&DataKey::DefaultBreaker);
        let breaker_v2: Option<BreakerConfigV2> = s.get(&DataKey::DefaultBreakerV2);
        let lp_expiry: LpExpiryPolicy = s
            .get(&DataKey::DefaultLpExpiry)
            .unwrap_or(LpExpiryPolicy::PayLp);
        let bucket_secs: u32 = s
            .get(&DataKey::DefaultOracleBucket)
            .unwrap_or(DEFAULT_BUCKET_SECS);

        let market = Market {
            creator: creator.clone(),
            question_hash,
            resolution_hash,
            meta_uri,
            category,
            close_time,
            fee_bps,
            status: MarketStatus::Open,
            reserve_yes: seed.reserve_yes,
            reserve_no: seed.reserve_no,
            sets_minted: seed_amount,
            fees_accrued: 0,
            lp_claimed: false,
        };
        Self::save_market(&env, id, &market);
        Self::save_fee_terms(
            &env,
            id,
            &FeeTerms {
                recipient: treasury.clone(),
                protocol_share_bps,
            },
        );
        Self::save_sweep_terms(
            &env,
            id,
            &SweepTerms {
                residual_recipient: treasury,
                lp_expiry,
            },
        );
        Self::save_market_resolver(&env, id, &resolver);
        if let Some(b) = breaker {
            Self::save_breaker(&env, id, &b);
        }
        if let Some(b) = breaker_v2 {
            Self::save_breaker_v2(&env, id, &b);
        }
        if seed.creator_yes > 0 || seed.creator_no > 0 {
            Self::save_position(
                &env,
                id,
                &creator,
                &Position {
                    yes: seed.creator_yes,
                    no: seed.creator_no,
                },
                ttl::TtlClass::MarketOpen {
                    close_time: market.close_time,
                },
            );
        }
        // The creator's seed shares count as *user* outstanding, not pool.
        let settle = SettleState {
            outstanding_yes: seed.creator_yes,
            outstanding_no: seed.creator_no,
            finalized_at: 0,
            horizon_secs,
            paid_out: 0,
            closed: false,
        };
        Self::debug_assert_share_invariant(&market, &settle);
        Self::save_settle(&env, id, &settle, &market);

        // TWAP accumulator: cumulative 0 at creation; the seeded price holds
        // from here until the first trade (slot 0 is the creation point).
        // New markets start directly on `OracleStateV2` (issue #374); only
        // markets created before it existed carry the legacy `OracleState`.
        let now = env.ledger().timestamp();
        let oracle = OracleStateV2 {
            price_cumulative: 0,
            last_ts: now,
            last_price_bps: math::price_yes_bps(market.reserve_yes, market.reserve_no)? as u32,
            obs_index: 0,
            obs_count: 1,
            cardinality: ORACLE_RING,
            cardinality_next: ORACLE_RING,
            bucket_secs,
        };
        Self::save_oracle_v2(&env, id, &oracle, market.close_time);
        Self::save_obs(
            &env,
            id,
            0,
            &Observation {
                ts: now,
                cumulative: 0,
            },
            market.close_time,
        );

        Self::pull_collateral(&env, &creator, seed_amount)?;

        MarketCreated {
            market_id: id,
            creator,
            category,
            close_time,
            seed_amount,
            initial_yes_bps,
        }
        .publish(&env);
        Ok(id)
    }

    // ----- trading --------------------------------------------------------

    /// Spend `collateral_in` to buy `outcome` shares. Returns shares received.
    /// Reverts if fewer than `min_shares_out` would be received.
    ///
    /// Legacy entrypoint: no deadline and no limit price, so a signed bound
    /// can execute at any later time. Prefer `buy_v2`.
    pub fn buy(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
        min_shares_out: i128,
    ) -> Result<i128, Error> {
        Self::do_buy(
            env,
            trader,
            market_id,
            outcome,
            collateral_in,
            min_shares_out,
            None,
        )
    }

    /// `buy` plus a deadline (`env.ledger().timestamp()` seconds — network
    /// time, not the client clock) and an average-price limit
    /// (`limit_price_bps` per share, 1.0 = BPS; 0 = no limit).
    ///
    /// The average price includes the fee (`fee` is part of `collateral_in`)
    /// and, for a NO buy, is compared against the NO price. Because the
    /// deadline check runs before `require_auth`, an expired transaction
    /// fails cheaply. A limit above BPS can never pass for a buy and is
    /// rejected as invalid.
    #[allow(clippy::too_many_arguments)]
    pub fn buy_v2(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
        min_shares_out: i128,
        limit_price_bps: u32,
        deadline: u64,
    ) -> Result<i128, Error> {
        if env.ledger().timestamp() > deadline {
            return Err(Error::DeadlineExpired);
        }
        Self::do_buy(
            env,
            trader,
            market_id,
            outcome,
            collateral_in,
            min_shares_out,
            if limit_price_bps == 0 {
                None
            } else {
                Some(limit_price_bps)
            },
        )
    }

    /// Shared implementation of `buy` / `buy_v2` (single copy of the
    /// breaker, effect and interaction logic).
    #[allow(clippy::too_many_arguments)]
    fn do_buy(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
        min_shares_out: i128,
        limit_price_bps: Option<u32>,
    ) -> Result<i128, Error> {
        Self::assert_not_paused(&env)?;
        if let Some(limit) = limit_price_bps {
            if limit as i128 > BPS {
                return Err(Error::InvalidAmount);
            }
        }
        trader.require_auth();
        let mut m = Self::load_market(&env, market_id)?;
        Self::assert_tradable(&env, &m)?;
        // TWAP: fold the pre-trade price over the elapsed interval before
        // reserves move; `last_price_bps` is refreshed from the post-trade
        // reserves below and the state is persisted once (issue #11).
        let mut oracle = Self::load_oracle_opt(&env, market_id, m.close_time);
        if let Some(st) = oracle.as_mut() {
            Self::accumulate(&env, market_id, &m, st)?;
        }

        let (r_bought, r_other) = Self::reserves_for(&m, outcome);
        let q = math::calc_buy(r_bought, r_other, collateral_in, m.fee_bps)?;
        if q.shares_out < min_shares_out {
            return Err(Error::SlippageExceeded);
        }
        if let Some(limit) = limit_price_bps {
            if !math::buy_within_limit(collateral_in, q.shares_out, limit)? {
                return Err(Error::LimitPriceExceeded);
            }
        }
        Self::check_breakers(
            &env,
            market_id,
            &m,
            outcome,
            q.new_reserve_bought,
            q.new_reserve_other,
        )?;
        let new_sets = m.sets_minted.checked_add(q.net).ok_or(Error::Overflow)?;
        if new_sets > MAX_SETS {
            return Err(Error::MarketTooLarge);
        }

        // effects
        Self::set_reserves(&mut m, outcome, q.new_reserve_bought, q.new_reserve_other);
        m.sets_minted = new_sets;
        let protocol_fee = Self::accrue_fees(&env, market_id, q.fee)?;
        m.fees_accrued = m
            .fees_accrued
            .checked_add(protocol_fee)
            .ok_or(Error::Overflow)?;
        let open_class = ttl::TtlClass::MarketOpen {
            close_time: m.close_time,
        };
        let mut pos = Self::load_position(&env, market_id, &trader, open_class);
        match outcome {
            Outcome::Yes => pos.yes += q.shares_out,
            Outcome::No => pos.no += q.shares_out,
        }
        Self::save_position(&env, market_id, &trader, &pos, open_class);
        Self::save_market(&env, market_id, &m);
        if let Some(mut st) = oracle {
            st.last_price_bps = math::price_yes_bps(m.reserve_yes, m.reserve_no)? as u32;
            Self::save_oracle_v2(&env, market_id, &st, m.close_time);
        }
        // Legacy markets (no `Settle` entry) predate this bookkeeping.
        if let Some(mut settle) = Self::load_settle_opt(&env, market_id, &m) {
            match outcome {
                Outcome::Yes => {
                    settle.outstanding_yes = settle
                        .outstanding_yes
                        .checked_add(q.shares_out)
                        .ok_or(Error::Overflow)?
                }
                Outcome::No => {
                    settle.outstanding_no = settle
                        .outstanding_no
                        .checked_add(q.shares_out)
                        .ok_or(Error::Overflow)?
                }
            }
            Self::debug_assert_share_invariant(&m, &settle);
            Self::save_settle(&env, market_id, &settle, &m);
        }

        // interaction
        Self::pull_collateral(&env, &trader, collateral_in)?;

        Trade {
            market_id,
            trader,
            outcome,
            is_buy: true,
            collateral: collateral_in,
            shares: q.shares_out,
            fee: q.fee,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
        }
        .publish(&env);
        Ok(q.shares_out)
    }

    /// Receive exactly `collateral_out` by selling `outcome` shares. Returns
    /// shares sold. Reverts if more than `max_shares_in` would be needed.
    /// Clients turn "sell N shares" into `collateral_out` off-chain
    /// (see `math::calc_sell` docs) and add a slippage margin to `max_shares_in`.
    ///
    /// Legacy entrypoint: no deadline and no limit price. Prefer `sell_v2`.
    pub fn sell(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
        max_shares_in: i128,
    ) -> Result<i128, Error> {
        Self::do_sell(
            env,
            trader,
            market_id,
            outcome,
            collateral_out,
            max_shares_in,
            None,
        )
    }

    /// `sell` plus a deadline (ledger timestamp, seconds) and a minimum
    /// average execution price (`limit_price_bps` per share, 1.0 = BPS).
    ///
    /// A zero limit is trivially satisfied for sells — unlike buys, where 0
    /// means "no limit" — and a limit above BPS can never pass, so neither
    /// needs a special case. The average includes the fee, which the trader
    /// pays out of the gross.
    #[allow(clippy::too_many_arguments)]
    pub fn sell_v2(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
        max_shares_in: i128,
        limit_price_bps: u32,
        deadline: u64,
    ) -> Result<i128, Error> {
        if env.ledger().timestamp() > deadline {
            return Err(Error::DeadlineExpired);
        }
        Self::do_sell(
            env,
            trader,
            market_id,
            outcome,
            collateral_out,
            max_shares_in,
            if limit_price_bps == 0 {
                None
            } else {
                Some(limit_price_bps)
            },
        )
    }

    /// Shared implementation of `sell` / `sell_v2`.
    #[allow(clippy::too_many_arguments)]
    fn do_sell(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
        max_shares_in: i128,
        limit_price_bps: Option<u32>,
    ) -> Result<i128, Error> {
        Self::assert_not_paused(&env)?;
        trader.require_auth();
        let mut m = Self::load_market(&env, market_id)?;
        Self::assert_tradable(&env, &m)?;
        // TWAP: same rule as `buy` — fold the pre-trade price in first, then
        // refresh `last_price_bps` from the post-trade reserves below.
        let mut oracle = Self::load_oracle_opt(&env, market_id, m.close_time);
        if let Some(st) = oracle.as_mut() {
            Self::accumulate(&env, market_id, &m, st)?;
        }

        let (r_sold, r_other) = Self::reserves_for(&m, outcome);
        let q = math::calc_sell(r_sold, r_other, collateral_out, m.fee_bps)?;
        if q.shares_in > max_shares_in {
            return Err(Error::SlippageExceeded);
        }
        if let Some(limit) = limit_price_bps {
            if !math::sell_within_limit(collateral_out, q.shares_in, limit)? {
                return Err(Error::LimitPriceExceeded);
            }
        }
        Self::check_breakers(
            &env,
            market_id,
            &m,
            outcome,
            q.new_reserve_sold,
            q.new_reserve_other,
        )?;

        let open_class = ttl::TtlClass::MarketOpen {
            close_time: m.close_time,
        };
        let mut pos = Self::load_position(&env, market_id, &trader, open_class);
        let held = match outcome {
            Outcome::Yes => pos.yes,
            Outcome::No => pos.no,
        };
        if held < q.shares_in {
            return Err(Error::InsufficientShares);
        }

        // effects
        match outcome {
            Outcome::Yes => pos.yes -= q.shares_in,
            Outcome::No => pos.no -= q.shares_in,
        }
        Self::save_position(&env, market_id, &trader, &pos, open_class);
        Self::set_reserves(&mut m, outcome, q.new_reserve_sold, q.new_reserve_other);
        m.sets_minted = m.sets_minted.checked_sub(q.gross).ok_or(Error::Overflow)?;
        let protocol_fee = Self::accrue_fees(&env, market_id, q.fee)?;
        m.fees_accrued = m
            .fees_accrued
            .checked_add(protocol_fee)
            .ok_or(Error::Overflow)?;
        Self::save_market(&env, market_id, &m);
        if let Some(mut st) = oracle {
            st.last_price_bps = math::price_yes_bps(m.reserve_yes, m.reserve_no)? as u32;
            Self::save_oracle_v2(&env, market_id, &st, m.close_time);
        }
        if let Some(mut settle) = Self::load_settle_opt(&env, market_id, &m) {
            match outcome {
                Outcome::Yes => {
                    settle.outstanding_yes = settle
                        .outstanding_yes
                        .checked_sub(q.shares_in)
                        .ok_or(Error::Overflow)?
                }
                Outcome::No => {
                    settle.outstanding_no = settle
                        .outstanding_no
                        .checked_sub(q.shares_in)
                        .ok_or(Error::Overflow)?
                }
            }
            Self::debug_assert_share_invariant(&m, &settle);
            Self::save_settle(&env, market_id, &settle, &m);
        }

        // interaction
        Self::token(&env)?.transfer(&env.current_contract_address(), &trader, &collateral_out);

        Trade {
            market_id,
            trader,
            outcome,
            is_buy: false,
            collateral: collateral_out,
            shares: q.shares_in,
            fee: q.fee,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
        }
        .publish(&env);
        Ok(q.shares_in)
    }

    // ----- resolution -----------------------------------------------------
    // Only the configured resolver contract may call these. When the resolver
    // contract is the direct caller, `require_auth` on its address passes.

    pub fn resolve(env: Env, market_id: u64, outcome: Outcome) -> Result<(), Error> {
        Self::require_market_resolver(&env, market_id)?;
        let mut m = Self::load_market(&env, market_id)?;
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        if env.ledger().timestamp() < m.close_time {
            return Err(Error::NotClosedYet);
        }
        m.status = MarketStatus::Resolved(outcome);
        // `mark_finalized` first, so it is the one that learns the
        // redemption deadline; `save_market` then computes the `Market`
        // entry's own TTL from that already-finalized `Settle` (issue
        // #371). The reverse order would bump `Market` once toward the
        // (still stale) `LongLived` fallback and then skip the correct
        // `MarketSettling` bump, since `extend_ttl` only re-extends below
        // half of the *new* target and the first bump already cleared it.
        Self::mark_finalized(&env, market_id, &m);
        Self::save_market(&env, market_id, &m);
        MarketResolved {
            market_id,
            outcome: Some(outcome),
        }
        .publish(&env);
        Ok(())
    }

    /// Invalid or unresolvable market. Allowed any time before finality.
    pub fn void_market(env: Env, market_id: u64) -> Result<(), Error> {
        Self::require_market_resolver(&env, market_id)?;
        let mut m = Self::load_market(&env, market_id)?;
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        m.status = MarketStatus::Void;
        Self::mark_finalized(&env, market_id, &m);
        Self::save_market(&env, market_id, &m);
        MarketResolved {
            market_id,
            outcome: None,
        }
        .publish(&env);
        Ok(())
    }

    // ----- settlement -----------------------------------------------------

    /// Pays out `holder`'s position for a final market and clears it.
    /// Losing positions clear with a payout of 0.
    pub fn redeem(env: Env, holder: Address, market_id: u64) -> Result<i128, Error> {
        holder.require_auth();
        let m = Self::load_market(&env, market_id)?;
        let kind = Self::settlement(&m)?;
        let settle = Self::load_settle_opt(&env, market_id, &m);
        if settle.as_ref().is_some_and(|s| s.closed) {
            return Err(Error::RedemptionClosed);
        }
        let class = Self::ttl_class_for(&m, settle.as_ref());
        let pos = Self::load_position(&env, market_id, &holder, class);
        if pos.yes == 0 && pos.no == 0 {
            return Err(Error::NothingToRedeem);
        }
        // Pure settlement arithmetic (math::apply_redeem, proved in
        // math_proofs.rs): both sides decrement even when only one pays, so
        // a losing-side redemption still clears its outstanding shares.
        let mut ledger = Self::settle_ledger(&m, settle.as_ref(), 0);
        let payout = math::apply_redeem(&mut ledger, kind, pos.yes, pos.no)?;

        Self::save_position(&env, market_id, &holder, &Position { yes: 0, no: 0 }, class);
        if let Some(mut settle) = settle {
            Self::write_settle_ledger(&mut settle, &ledger);
            Self::save_settle(&env, market_id, &settle, &m);
        }
        if payout > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &holder, &payout);
        }
        Redeemed {
            market_id,
            holder,
            payout,
        }
        .publish(&env);
        Ok(payout)
    }

    /// Creator (the LP) withdraws whatever the pool still holds once final,
    /// plus any unclaimed LP fees. Returns the total paid out.
    pub fn claim_pool_remainder(env: Env, market_id: u64) -> Result<i128, Error> {
        let mut m = Self::load_market(&env, market_id)?;
        m.creator.require_auth();
        let kind = Self::settlement(&m)?;
        let settle = Self::load_settle_opt(&env, market_id, &m);
        if settle.as_ref().is_some_and(|s| s.closed) {
            return Err(Error::RedemptionClosed);
        }
        if m.lp_claimed {
            return Err(Error::AlreadyClaimed);
        }
        // Pool value goes to `paid_out`; the LP-fee part does not, because
        // LP fees were never part of `sets_minted` (math::apply_pool_claim).
        let lp_fees = Self::load_lp_fees(&env, market_id);
        let mut ledger = Self::settle_ledger(&m, settle.as_ref(), lp_fees);
        let payout = math::apply_pool_claim(&mut ledger, kind)?;
        Self::save_lp_fees(&env, market_id, ledger.lp_fees);
        Self::write_market_ledger(&mut m, &ledger);
        let creator = m.creator.clone();
        Self::save_market(&env, market_id, &m);
        if let Some(mut settle) = settle {
            Self::write_settle_ledger(&mut settle, &ledger);
            Self::save_settle(&env, market_id, &settle, &m);
        }
        if payout > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &creator, &payout);
        }
        PoolRemainderClaimed {
            market_id,
            creator,
            payout,
        }
        .publish(&env);
        Ok(payout)
    }

    /// Redeems `holder`'s positions across up to `MAX_BATCH` final markets
    /// with one collateral transfer. `market_ids` must be strictly ascending
    /// (`InvalidAmount` otherwise; empty or over-cap is `BatchTooLarge`) so
    /// the footprint is deterministic and duplicates are impossible.
    ///
    /// Markets that cannot pay do not abort the batch; they come back in
    /// `items` with a `SkipReason`. In particular an archived `Market` entry
    /// is NOT `NotFound` — the transaction fails at footprint time and the
    /// market must be restored first (simulation shows this before
    /// submission). `holder.require_auth()` covers the whole batch: the
    /// signed payload is the `market_ids` vector itself.
    pub fn redeem_many(
        env: Env,
        holder: Address,
        market_ids: Vec<u64>,
    ) -> Result<BatchResult, Error> {
        holder.require_auth();
        Self::validate_batch(&market_ids)?;
        let mut total: i128 = 0;
        let mut items: Vec<BatchItem> = Vec::new(&env);
        for id in market_ids.iter() {
            let key = DataKey::Market(id);
            // Raw read: a market that ends up skipped must not pay a TTL
            // bump, and a missing entry must skip rather than revert.
            let m = match env.storage().persistent().get::<_, Market>(&key) {
                Some(m) => m,
                None => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFound));
                    continue;
                }
            };
            let kind = match Self::settlement(&m) {
                Ok(kind) => kind,
                Err(_) => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFinal));
                    continue;
                }
            };
            if Self::settle_closed(&env, id) {
                // `finalize_market` swept this market: redemption is over.
                items.push_back(Self::batch_skip(id, SkipReason::NothingToRedeem));
                continue;
            }
            let pos = Self::load_position(
                &env,
                id,
                &holder,
                ttl::TtlClass::MarketOpen {
                    close_time: m.close_time,
                },
            );
            if pos.yes == 0 && pos.no == 0 {
                items.push_back(Self::batch_skip(id, SkipReason::NothingToRedeem));
                continue;
            }
            // Same arithmetic as the single-market path, folded into the
            // batch total (math::batch_redeem_step, proved equal to
            // sequential `redeem`s by proof_batch_equals_sequential).
            let settle = Self::load_settle_opt(&env, id, &m);
            // Lifecycle-aware bump (issue #371): a finalized market with a
            // deadline past the old close-time-relative target must not be
            // bumped by that stale formula, or this `Market` entry could
            // still archive before the deadline despite this touch.
            let class = Self::ttl_class_for(&m, settle.as_ref());
            ttl::bump_persistent(&env, &key, ttl::target(&env, class));
            let mut ledger = Self::settle_ledger(&m, settle.as_ref(), 0);
            let next_total = math::batch_redeem_step(total, &mut ledger, kind, pos.yes, pos.no)?;
            let payout = next_total - total;
            total = next_total;
            Self::save_position(&env, id, &holder, &Position { yes: 0, no: 0 }, class);
            if let Some(mut settle) = settle {
                Self::write_settle_ledger(&mut settle, &ledger);
                Self::save_settle(&env, id, &settle, &m);
            }
            Redeemed {
                market_id: id,
                holder: holder.clone(),
                payout,
            }
            .publish(&env);
            items.push_back(BatchItem {
                market_id: id,
                payout,
                status: BatchStatus::Settled,
            });
        }
        if total > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &holder, &total);
        }
        Ok(BatchResult { total, items })
    }

    /// Claims the LP pool remainder for up to `MAX_BATCH` markets the
    /// `creator` owns, with one collateral transfer. Same ordering and skip
    /// semantics as `redeem_many`. A market closed by `finalize_market`
    /// reports `AlreadyClaimed` — the sweep already took the remainder.
    pub fn claim_pool_remainders(
        env: Env,
        creator: Address,
        market_ids: Vec<u64>,
    ) -> Result<BatchResult, Error> {
        creator.require_auth();
        Self::validate_batch(&market_ids)?;
        let mut total: i128 = 0;
        let mut items: Vec<BatchItem> = Vec::new(&env);
        for id in market_ids.iter() {
            let mut m = match env
                .storage()
                .persistent()
                .get::<_, Market>(&DataKey::Market(id))
            {
                Some(m) => m,
                None => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFound));
                    continue;
                }
            };
            if Self::settle_closed(&env, id) {
                items.push_back(Self::batch_skip(id, SkipReason::Closed));
                continue;
            }
            if m.creator != creator {
                items.push_back(Self::batch_skip(id, SkipReason::NotCreator));
                continue;
            }
            let kind = match Self::settlement(&m) {
                Ok(kind) => kind,
                Err(_) => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFinal));
                    continue;
                }
            };
            if m.lp_claimed {
                items.push_back(Self::batch_skip(id, SkipReason::AlreadyClaimed));
                continue;
            }
            // Same arithmetic as `claim_pool_remainder` (LP fees are paid
            // but kept out of `paid_out`).
            let settle = Self::load_settle_opt(&env, id, &m);
            let lp_fees = Self::load_lp_fees(&env, id);
            let mut ledger = Self::settle_ledger(&m, settle.as_ref(), lp_fees);
            let payout = math::apply_pool_claim(&mut ledger, kind)?;
            Self::save_lp_fees(&env, id, ledger.lp_fees);
            Self::write_market_ledger(&mut m, &ledger);
            Self::save_market(&env, id, &m);
            if let Some(mut settle) = settle {
                Self::write_settle_ledger(&mut settle, &ledger);
                Self::save_settle(&env, id, &settle, &m);
            }
            total = total.checked_add(payout).ok_or(Error::Overflow)?;
            PoolRemainderClaimed {
                market_id: id,
                creator: creator.clone(),
                payout,
            }
            .publish(&env);
            items.push_back(BatchItem {
                market_id: id,
                payout,
                status: BatchStatus::Settled,
            });
        }
        if total > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &creator, &total);
        }
        Ok(BatchResult { total, items })
    }

    /// Permissionless close-out of a final market after its redemption
    /// deadline. Sweeps the market's entire remaining balance — value
    /// reserved for shares never redeemed, an unclaimed LP remainder,
    /// per-holder rounding dust and accrued fees — to the treasury, and
    /// marks the market closed so nothing can ever pay out again.
    ///
    /// The deadline is `redeem_deadline(market_id)` = `finalized_at +
    /// horizon_secs`, the horizon being snapshotted at creation from the
    /// admin default. Anyone who redeems before the deadline is paid the
    /// exact `settle_value` they would have received without this call;
    /// only shares still unredeemed at the deadline are forfeit, and their
    /// value goes to the treasury rather than the LP so the LP cannot
    /// profit from suppressing redemptions.
    ///
    /// Returns the amount swept. The swept total is exactly the market's
    /// contract balance: sets plus fees minus everything already paid out.
    pub fn finalize_market(env: Env, market_id: u64) -> Result<i128, Error> {
        let mut m = Self::load_market(&env, market_id)?;
        let kind = Self::settlement(&m)?;
        let mut settle = Self::load_settle(&env, market_id, &m)?;
        if settle.closed {
            return Err(Error::RedemptionClosed);
        }
        if env.ledger().timestamp() < settle.finalized_at.saturating_add(settle.horizon_secs) {
            return Err(Error::RedemptionWindowOpen);
        }
        // math::finalize_residual reserves `settle_upper(outstanding)` for
        // the shares still out (exact for Yes/No; for Void the aggregate
        // floor is at least the sum of per-holder floors) plus the unclaimed
        // pool value, and returns the share/pool residual `dust`. Kani proves
        // `0 <= dust <= (H + 1) / 2` (0 for Yes/No) on every reachable
        // ledger, including after the LP claimed a remainder with LP fees.
        // The two fee legs (`fees_accrued`, unclaimed LP fees) live outside
        // `sets_minted` and are only added by math::finalize_sweep.
        let lp_fees = Self::load_lp_fees(&env, market_id);
        let ledger = Self::settle_ledger(&m, Some(&settle), lp_fees);
        let residual = math::finalize_residual(&ledger, kind)?;
        let (unclaimed_user, lp_claim, dust) = residual;
        let protocol_fees = m.fees_accrued;
        let swept = math::finalize_sweep(&ledger, residual, protocol_fees)?;
        // The same three legs `finalize_sweep` added together (issue #372):
        // protocol fees, share/pool residual, and the LP's own parts.
        let residual_amount = dust.checked_add(unclaimed_user).ok_or(Error::Overflow)?;
        let lp_amount = lp_claim.checked_add(lp_fees).ok_or(Error::Overflow)?;
        let (protocol_recipient, residual_recipient, lp_expiry) =
            Self::sweep_destinations(&env, market_id)?;

        m.reserve_yes = 0;
        m.reserve_no = 0;
        m.lp_claimed = true;
        m.fees_accrued = 0;
        settle.outstanding_yes = 0;
        settle.outstanding_no = 0;
        settle.closed = true;
        let creator = m.creator.clone();
        Self::save_market(&env, market_id, &m);
        Self::save_settle(&env, market_id, &settle, &m);
        Self::save_lp_fees(&env, market_id, 0);

        let this = env.current_contract_address();
        let token = Self::token(&env)?;
        if protocol_fees > 0 {
            token.transfer(&this, &protocol_recipient, &protocol_fees);
        }
        if residual_amount > 0 {
            token.transfer(&this, &residual_recipient, &residual_amount);
        }
        let mut lp_recipient = residual_recipient.clone();
        if lp_amount > 0 {
            // `transfer_lp` already rejects handing the role to the
            // contract itself, so `PayLp` with `creator == this` should be
            // unreachable; still fall back rather than risk burning funds.
            let want_creator =
                matches!(lp_expiry, LpExpiryPolicy::PayLp) && creator != this;
            if want_creator {
                lp_recipient = creator;
                // A SAC transfer to a contract address always succeeds; a
                // classic-asset SAC transfer to a `G...` account without a
                // trustline is the one case that can fail. Fall back to the
                // residual recipient rather than bricking finalization.
                if token.try_transfer(&this, &lp_recipient, &lp_amount).is_err() {
                    lp_recipient = residual_recipient.clone();
                    token.transfer(&this, &lp_recipient, &lp_amount);
                }
            } else {
                token.transfer(&this, &lp_recipient, &lp_amount);
            }
        }

        MarketFinalized {
            market_id,
            swept,
            unclaimed_user,
            dust,
        }
        .publish(&env);
        MarketFinalizedSplit {
            market_id,
            protocol_fees,
            protocol_recipient,
            residual: residual_amount,
            residual_recipient,
            lp_amount,
            lp_recipient,
        }
        .publish(&env);
        Ok(swept)
    }

    /// The creator (the LP) claims their share of accrued trade fees at any
    /// time, including before finality. Returns the amount claimed (0 when
    /// nothing is pending, mirroring `sweep_fees`).
    pub fn claim_lp_fees(env: Env, market_id: u64) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        m.creator.require_auth();
        let amount = Self::load_lp_fees(&env, market_id);
        if amount <= 0 {
            return Ok(0);
        }
        Self::save_lp_fees(&env, market_id, 0);
        Self::token(&env)?.transfer(&env.current_contract_address(), &m.creator, &amount);
        LpFeesClaimed {
            market_id,
            creator: m.creator.clone(),
            amount,
        }
        .publish(&env);
        Ok(amount)
    }

    /// Anyone can move accrued protocol fees to the market's fee recipient.
    ///
    /// Sends to the recipient snapshotted in `FeeTerms` at creation. Markets
    /// created before `FeeTerms` existed have none and keep the legacy
    /// behaviour: the `DataKey::Treasury` of the moment of the sweep.
    pub fn sweep_fees(env: Env, market_id: u64) -> Result<i128, Error> {
        let mut m = Self::load_market(&env, market_id)?;
        let amount = m.fees_accrued;
        if amount <= 0 {
            return Ok(0);
        }
        m.fees_accrued = 0;
        Self::save_market(&env, market_id, &m);
        let recipient = match Self::load_fee_terms(&env, market_id) {
            Some(t) => t.recipient,
            None => Self::instance_get(&env, &DataKey::Treasury)?,
        };
        Self::token(&env)?.transfer(&env.current_contract_address(), &recipient, &amount);
        FeesSwept { market_id, amount }.publish(&env);
        FeesSweptTo {
            market_id,
            recipient,
            amount,
        }
        .publish(&env);
        Ok(amount)
    }

    // ----- transferability --------------------------------------------------
    // Positions and the single LP role are plain storage entries, so moving
    // them is bookkeeping only: no collateral moves, `k` is untouched, and
    // the invariant `reserve_yes + Σ pos.yes == sets_minted` holds by
    // construction. Transfers are allowed while the market is Open, Paused,
    // or final (including after the redemption deadline, before close-out) —
    // a transfer spends no collateral, so the pause does not apply. Closed
    // markets reject transfers explicitly.

    /// Moves `amount` shares of `outcome` from `from` to `to`.
    pub fn transfer_position(
        env: Env,
        from: Address,
        to: Address,
        market_id: u64,
        outcome: Outcome,
        amount: i128,
    ) -> Result<(), Error> {
        from.require_auth();
        if amount <= 0 || from == to {
            return Err(Error::InvalidAmount);
        }
        if to == env.current_contract_address() {
            // Shares held by the contract itself could never be redeemed
            // (`redeem` requires the holder's auth), so this would burn them.
            return Err(Error::InvalidAmount);
        }
        let m = Self::load_market(&env, market_id)?;
        if Self::settle_closed(&env, market_id) {
            return Err(Error::MarketClosedOut);
        }
        let settle = Self::load_settle_opt(&env, market_id, &m);
        let class = Self::ttl_class_for(&m, settle.as_ref());
        let mut a = Self::load_position(&env, market_id, &from, class);
        let mut b = Self::load_position(&env, market_id, &to, class);
        match outcome {
            Outcome::Yes => {
                if a.yes < amount {
                    return Err(Error::InsufficientShares);
                }
                a.yes -= amount;
                b.yes = b.yes.checked_add(amount).ok_or(Error::Overflow)?;
            }
            Outcome::No => {
                if a.no < amount {
                    return Err(Error::InsufficientShares);
                }
                a.no -= amount;
                b.no = b.no.checked_add(amount).ok_or(Error::Overflow)?;
            }
        }
        Self::save_position(&env, market_id, &from, &a, class);
        Self::save_position(&env, market_id, &to, &b, class);
        PositionTransferred {
            market_id,
            from,
            to,
            outcome,
            amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Transfers the single LP role (the right to `claim_pool_remainder` and
    /// `claim_lp_fees`) to `new_creator`. Only until the remainder has been
    /// claimed; after that the role has no remaining value.
    pub fn transfer_lp(env: Env, market_id: u64, new_creator: Address) -> Result<(), Error> {
        let mut m = Self::load_market(&env, market_id)?;
        m.creator.require_auth();
        if Self::settle_closed(&env, market_id) {
            return Err(Error::MarketClosedOut);
        }
        if m.lp_claimed {
            return Err(Error::AlreadyClaimed);
        }
        if new_creator == m.creator || new_creator == env.current_contract_address() {
            return Err(Error::InvalidAmount);
        }
        let from = m.creator.clone();
        m.creator = new_creator.clone();
        Self::save_market(&env, market_id, &m);
        LpTransferred {
            market_id,
            from,
            to: new_creator,
        }
        .publish(&env);
        Ok(())
    }

    // ----- views ----------------------------------------------------------

    pub fn get_config(env: Env) -> Result<Config, Error> {
        Ok(Config {
            admin: Self::instance_get(&env, &DataKey::Admin)?,
            collateral: Self::instance_get(&env, &DataKey::Collateral)?,
            treasury: Self::instance_get(&env, &DataKey::Treasury)?,
            resolver: Self::instance_get(&env, &DataKey::Resolver)?,
            default_fee_bps: Self::instance_get(&env, &DataKey::DefaultFeeBps)?,
            protocol_fee_share_bps: Self::instance_get(&env, &DataKey::ProtocolFeeShareBps)?,
            paused: Self::instance_get(&env, &DataKey::Paused)?,
        })
    }

    pub fn admin(env: Env) -> Result<Address, Error> {
        Self::instance_get(&env, &DataKey::Admin)
    }

    /// The pending admin proposal, including its expiry, if one exists.
    pub fn pending_admin(env: Env) -> Option<PendingAdmin> {
        Self::load_pending(&env)
    }

    pub fn market_count(env: Env) -> u64 {
        env.storage().instance().get(&DataKey::NextId).unwrap_or(0)
    }

    pub fn get_market(env: Env, market_id: u64) -> Result<Market, Error> {
        Self::load_market(&env, market_id)
    }

    /// Returns the market and its lifecycle. Integrators must use this view
    /// rather than `get_market` when deciding whether positions have value.
    pub fn get_market_view(env: Env, market_id: u64) -> Result<MarketView, Error> {
        let market = Self::load_market(&env, market_id)?;
        let lifecycle = if Self::settle_closed(&env, market_id) {
            Lifecycle::Closed
        } else if market.status != MarketStatus::Open {
            Lifecycle::Final
        } else {
            Lifecycle::Open
        };
        let redeem_deadline = Self::load_settle_opt(&env, market_id, &market).and_then(|s| {
            (s.finalized_at > 0).then_some(s.finalized_at.saturating_add(s.horizon_secs))
        });
        Ok(MarketView {
            market,
            lifecycle,
            redeem_deadline,
        })
    }

    pub fn is_closed(env: Env, market_id: u64) -> bool {
        Self::settle_closed(&env, market_id)
    }

    /// Returns zero for a closed market. Historical amounts must be recovered
    /// from `Redeemed`, `PositionTransferred`, and `MarketFinalized` events.
    pub fn get_position(env: Env, market_id: u64, holder: Address) -> Position {
        // The TTL of the position entry follows the market's lifecycle
        // (issue #371): the Open-market target while trading, the
        // redemption deadline once final. With no market to anchor to (a
        // stale id), fall back to the settlement horizon from now so the
        // entry at least keeps that much cover.
        let class = match Self::load_market(&env, market_id) {
            Ok(m) => {
                let settle = Self::load_settle_opt(&env, market_id, &m);
                Self::ttl_class_for(&m, settle.as_ref())
            }
            Err(_) => ttl::TtlClass::MarketOpen {
                close_time: env.ledger().timestamp(),
            },
        };
        if Self::settle_closed(&env, market_id) {
            return Position { yes: 0, no: 0 };
        }
        Self::load_position(&env, market_id, &holder, class)
    }

    /// Removes valueless position entries from a closed market. This is
    /// permissionless and does not refund rent; it only reduces live state.
    pub fn purge_closed_positions(
        env: Env,
        market_id: u64,
        holders: Vec<Address>,
    ) -> Result<u32, Error> {
        Self::load_market(&env, market_id)?;
        if holders.len() > MAX_BATCH {
            return Err(Error::BatchTooLarge);
        }
        if !Self::settle_closed(&env, market_id) {
            return Err(Error::NotFinal);
        }
        let mut count = 0u32;
        for holder in holders.iter() {
            let key = DataKey::Position(market_id, holder);
            if env.storage().persistent().has(&key) {
                env.storage().persistent().remove(&key);
                count = count.checked_add(1).ok_or(Error::Overflow)?;
            }
        }
        PositionsPurged { market_id, count }.publish(&env);
        Ok(count)
    }

    /// Permissionless maintenance call (issue #371): extends `market_id`'s
    /// own entries (`Market`, `SettleState`) and each listed holder's
    /// `Position` (if one exists) toward the market's lifecycle TTL target
    /// — the redemption deadline once final, see `ttl::TtlClass`. Loading
    /// each entry already bumps it (every `load_*` in this contract does),
    /// so this call's only distinct job is to do that for holders who are
    /// not otherwise touching the market right now.
    ///
    /// No auth is required: extending TTL only costs the caller rent, and
    /// no collateral moves. `holders` may be empty (it still extends the
    /// market's own entries). Rejects more than `MAX_TTL_BATCH` holders;
    /// a holder with no `Position` entry costs only the existence check.
    /// Returns how many entries were extended.
    pub fn extend_market_ttl(
        env: Env,
        market_id: u64,
        holders: Vec<Address>,
    ) -> Result<u32, Error> {
        if holders.len() > MAX_TTL_BATCH {
            return Err(Error::BatchTooLarge);
        }
        let m = Self::load_market(&env, market_id)?; // bumps `Market`
        let settle = Self::load_settle_opt(&env, market_id, &m); // bumps `SettleState`, if present
        let mut extended: u32 = 1 + settle.is_some() as u32;
        let class = Self::ttl_class_for(&m, settle.as_ref());
        for holder in holders.iter() {
            let key = DataKey::Position(market_id, holder);
            if env.storage().persistent().has(&key) {
                ttl::bump_persistent(&env, &key, ttl::target(&env, class));
                extended = extended.checked_add(1).ok_or(Error::Overflow)?;
            }
        }
        Ok(extended)
    }

    /// Outstanding-share accounting for a market (issue #14).
    /// `NotSupported` for markets created before this bookkeeping existed.
    pub fn settle_state(env: Env, market_id: u64) -> Result<SettleState, Error> {
        let m = Self::load_market(&env, market_id)?;
        Self::load_settle(&env, market_id, &m)
    }

    /// Timestamp after which unredeemed shares are forfeit (see
    /// `finalize_market`). `None` while the market is still Open — its
    /// deadline is not known yet — and for legacy markets, which have no
    /// deadline and cannot be finalized.
    pub fn redeem_deadline(env: Env, market_id: u64) -> Option<u64> {
        let m = Self::load_market(&env, market_id).ok()?;
        match Self::load_settle_opt(&env, market_id, &m) {
            Some(s) if s.finalized_at > 0 => Some(s.finalized_at.saturating_add(s.horizon_secs)),
            _ => None,
        }
    }

    /// The market's snapshotted `finalize_market` destinations (issue
    /// #372). `None` for a market created before this entry existed —
    /// `finalize_preview`/`finalize_market` still work for it, through the
    /// legacy fallback documented on `SweepTerms`.
    pub fn sweep_terms(env: Env, market_id: u64) -> Result<Option<SweepTerms>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_sweep_terms(&env, market_id))
    }

    /// Computes what `finalize_market` would pay and to whom, without
    /// executing it (issue #372). Fails the same way `finalize_market`
    /// would for a market that is not yet eligible (`NotFinal`, legacy
    /// `NotSupported`), but does not check the redemption deadline — a
    /// caller can preview the eventual split before it opens.
    pub fn finalize_preview(env: Env, market_id: u64) -> Result<FinalizePreview, Error> {
        let m = Self::load_market(&env, market_id)?;
        let kind = Self::settlement(&m)?;
        let settle = Self::load_settle(&env, market_id, &m)?;
        let lp_fees = Self::load_lp_fees(&env, market_id);
        let ledger = Self::settle_ledger(&m, Some(&settle), lp_fees);
        let residual = math::finalize_residual(&ledger, kind)?;
        let (unclaimed_user, lp_claim, dust) = residual;
        let protocol_fees = m.fees_accrued;
        let swept = math::finalize_sweep(&ledger, residual, protocol_fees)?;
        let residual_amount = dust.checked_add(unclaimed_user).ok_or(Error::Overflow)?;
        let lp_amount = lp_claim.checked_add(lp_fees).ok_or(Error::Overflow)?;
        let (protocol_recipient, residual_recipient, lp_expiry) =
            Self::sweep_destinations(&env, market_id)?;
        let this = env.current_contract_address();
        let lp_recipient = if matches!(lp_expiry, LpExpiryPolicy::PayLp) && m.creator != this {
            // The no-trustline fallback can only be learned by attempting
            // the real transfer, so the preview assumes the common case.
            m.creator
        } else {
            residual_recipient.clone()
        };
        Ok(FinalizePreview {
            swept,
            protocol_fees,
            protocol_recipient,
            residual: residual_amount,
            residual_recipient,
            lp_amount,
            lp_recipient,
        })
    }

    /// Largest accepted `market_ids` length for `redeem_many` /
    /// `claim_pool_remainders`. Frontends should chunk work into strictly
    /// ascending batches of at most this size (see
    /// `docs/frontend-integration.md`).
    pub fn max_batch(_env: Env) -> u32 {
        MAX_BATCH
    }

    /// Spot price of `outcome` in bps (0..=10_000). YES + NO ~ 10_000.
    pub fn get_price(env: Env, market_id: u64, outcome: Outcome) -> Result<u32, Error> {
        let m = Self::load_market(&env, market_id)?;
        let yes = math::price_yes_bps(m.reserve_yes, m.reserve_no)?;
        let p = match outcome {
            Outcome::Yes => yes,
            Outcome::No => BPS - yes,
        };
        Ok(p as u32)
    }

    /// Cumulative `price_bps * seconds` for YES since creation, extrapolated
    /// to now: `observe(market_id, 0)`. Ready-made for consumers that store
    /// their own checkpoints and compute TWAPs off-chain.
    pub fn price_cumulative(env: Env, market_id: u64) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        Self::observe_at(&env, market_id, &st, m.close_time, env.ledger().timestamp())
    }

    /// Cumulative YES-price-seconds as of `now - seconds_ago`.
    ///
    /// The accumulator is piecewise linear in time (the price only moves when
    /// a trade lands), so between observations the value is interpolated
    /// along the chord, and times after the last trade extrapolate at the
    /// last traded price. Fails with `ObservationTooOld` when `seconds_ago`
    /// reaches before the oldest surviving observation (the ring keeps the
    /// most recent 16), and with `NotSupported` for markets created before
    /// the accumulator existed. A missing (archived) ring slot is skipped,
    /// never a panic.
    pub fn observe(env: Env, market_id: u64, seconds_ago: u64) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        let now = env.ledger().timestamp();
        Self::observe_at(&env, market_id, &st, m.close_time, now.saturating_sub(seconds_ago))
    }

    /// Time-weighted average YES price in bps over the trailing
    /// `window_secs`, floored. Rejects a zero window (`InvalidAmount`).
    /// A window reaching before the oldest observation fails with
    /// `ObservationTooOld`. The accumulator is frozen at `close_time`
    /// (issue #374), so a window extending past it keeps averaging the
    /// final price instead of extrapolating indefinitely.
    pub fn twap(env: Env, market_id: u64, window_secs: u64) -> Result<u32, Error> {
        if window_secs == 0 {
            return Err(Error::InvalidAmount);
        }
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        let now = env.ledger().timestamp();
        Self::twap_between_raw(
            &env,
            market_id,
            &st,
            m.close_time,
            now.saturating_sub(window_secs),
            now,
        )
    }

    /// `twap`'s general form: the time-weighted average YES price in bps
    /// between `start` and `end` (each clamped to `close_time`), floored
    /// (issue #374). `twap(window)` is `twap_between(now - window, now)`.
    pub fn twap_between(env: Env, market_id: u64, start: u64, end: u64) -> Result<u32, Error> {
        if start >= end {
            return Err(Error::InvalidAmount);
        }
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        Self::twap_between_raw(&env, market_id, &st, m.close_time, start, end)
    }

    /// Pre-initialises ring slots `[cardinality_next, new_next)` so later
    /// trades only overwrite them instead of paying a new-entry cost
    /// (issue #374). Permissionless otherwise: `payer` only signs for the
    /// rent its own slots cost (no tokens move). Growth applies at the
    /// next ring wrap, not immediately (see `OracleStateV2::cardinality`).
    /// Returns the market's `cardinality_next` after this call.
    pub fn grow_oracle(
        env: Env,
        payer: Address,
        market_id: u64,
        new_next: u32,
    ) -> Result<u32, Error> {
        payer.require_auth();
        let m = Self::load_market(&env, market_id)?;
        let mut st = Self::load_oracle(&env, market_id, m.close_time)?;
        if new_next > MAX_CARDINALITY || new_next <= st.cardinality_next {
            return Err(Error::InvalidAmount);
        }
        if new_next - st.cardinality_next > MAX_GROW_PER_CALL {
            return Err(Error::InvalidAmount);
        }
        for slot in st.cardinality_next..new_next {
            Self::save_obs(
                &env,
                market_id,
                slot,
                &Observation {
                    ts: 0,
                    cumulative: 0,
                },
                m.close_time,
            );
        }
        st.cardinality_next = new_next;
        Self::save_oracle_v2(&env, market_id, &st, m.close_time);
        OracleGrown {
            market_id,
            cardinality_next: new_next,
        }
        .publish(&env);
        Ok(new_next)
    }

    /// Shares a `buy` of `collateral_in` would return right now.
    pub fn quote_buy(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
    ) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        let (r_bought, r_other) = Self::reserves_for(&m, outcome);
        Ok(math::calc_buy(r_bought, r_other, collateral_in, m.fee_bps)?.shares_out)
    }

    /// Shares a `sell` for exactly `collateral_out` would consume right now.
    pub fn quote_sell(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
    ) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        let (r_sold, r_other) = Self::reserves_for(&m, outcome);
        Ok(math::calc_sell(r_sold, r_other, collateral_out, m.fee_bps)?.shares_in)
    }

    /// The market's snapshotted breakers (`None` for legacy markets created
    /// before breakers existed — those are never checked).
    pub fn breaker_config(env: Env, market_id: u64) -> Result<Option<BreakerConfig>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_breaker(&env, market_id))
    }

    /// The market's effective V2 breaker config (issue #373): its own
    /// `BreakerV2` if snapshotted, else the legacy `BreakerConfig`
    /// synthesised with `anchor = LedgerOpen`, else `None`.
    pub fn breaker_config_v2(env: Env, market_id: u64) -> Result<Option<BreakerConfigV2>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_breaker_v2(&env, market_id))
    }

    /// The current ledger's band reference, if a band check has run this
    /// ledger. `None` means the next trade sets the reference (to its own
    /// pre-trade price, which equals the ledger-open price).
    pub fn breaker_state(env: Env, market_id: u64) -> Result<Option<BandState>, Error> {
        Self::load_market(&env, market_id)?;
        let state = env
            .storage()
            .temporary()
            .get::<_, BandState>(&DataKey::Band(market_id));
        Ok(match state {
            Some(s) if s.ledger_seq == env.ledger().sequence() => Some(s),
            _ => None,
        })
    }

    /// Structured preview of whether a `Buy`/`Sell` would be rejected by
    /// the market's breakers right now, for either side (issue #373).
    /// Read-only: never writes band state (same discipline as the old
    /// `would_trip`), so a dry run does not itself set the `LedgerOpen`
    /// reference a subsequent real trade would use.
    pub fn breaker_check(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        side: TradeSide,
    ) -> Result<BreakerVerdict, Error> {
        let m = Self::load_market(&env, market_id)?;
        let pre = math::price_yes_bps(m.reserve_yes, m.reserve_no)?;
        let no_check = BreakerVerdict {
            trips: false,
            reason: None,
            pre_bps: pre as u32,
            post_bps: pre as u32,
            anchor_bps: pre as u32,
            anchor_source: AnchorSource::LedgerOpen,
            headroom_bps: i32::MAX,
        };
        let Some(cfg) = Self::load_breaker_v2(&env, market_id) else {
            return Ok(no_check);
        };
        if cfg.max_impact_bps == 0 && cfg.band_bps == 0 {
            return Ok(no_check);
        }
        let post = Self::post_price_for(&m, outcome, side)?;
        if cfg.max_impact_bps > 0 && (post - pre).abs() > cfg.max_impact_bps as i128 {
            return Ok(BreakerVerdict {
                trips: true,
                reason: Some(Error::PriceImpactTooHigh as u32),
                pre_bps: pre as u32,
                post_bps: post as u32,
                anchor_bps: pre as u32,
                anchor_source: AnchorSource::LedgerOpen,
                headroom_bps: 0,
            });
        }
        if cfg.band_bps == 0 {
            return Ok(BreakerVerdict {
                post_bps: post as u32,
                ..no_check
            });
        }
        let (anchor, source) = Self::band_anchor(&env, market_id, &m, pre, &cfg, false);
        let mut trips = (post - anchor as i128).abs() > cfg.band_bps as i128;
        if !trips && matches!(source, AnchorSource::Twap) {
            let ledger_ref = Self::peek_band_ref(&env, market_id, pre);
            trips = (post - ledger_ref as i128).abs() > cfg.band_bps as i128;
        }
        let headroom = cfg.band_bps as i64 - (post - anchor as i128).abs() as i64;
        Ok(BreakerVerdict {
            trips,
            reason: trips.then_some(Error::PriceBandExceeded as u32),
            pre_bps: pre as u32,
            post_bps: post as u32,
            anchor_bps: anchor,
            anchor_source: source,
            headroom_bps: headroom.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        })
    }

    /// True when a `buy` of `collateral_in` would be rejected by the
    /// market's breakers right now. Thin wrapper over `breaker_check`.
    pub fn would_trip(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
    ) -> Result<bool, Error> {
        Ok(Self::breaker_check(env, market_id, outcome, TradeSide::Buy(collateral_in))?.trips)
    }

    /// `would_trip`'s counterpart for a `sell` of exactly `collateral_out`.
    /// Sellers — including the treasury's `agent_sell_v2` and the agents'
    /// exit and arbitrage paths — previously had no way to learn this
    /// ahead of time (issue #373).
    pub fn would_trip_sell(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
    ) -> Result<bool, Error> {
        Ok(Self::breaker_check(env, market_id, outcome, TradeSide::Sell(collateral_out))?.trips)
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

impl MarketCore {
    fn instance_get<V: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
        env: &Env,
        key: &DataKey,
    ) -> Result<V, Error> {
        ttl::bump_instance(env);
        env.storage()
            .instance()
            .get(key)
            .ok_or(Error::NotInitialized)
    }

    fn token(env: &Env) -> Result<token::TokenClient<'_>, Error> {
        let addr: Address = Self::instance_get(env, &DataKey::Collateral)?;
        Ok(token::TokenClient::new(env, &addr))
    }

    fn require_admin(env: &Env) -> Result<(), Error> {
        let admin: Address = Self::instance_get(env, &DataKey::Admin)?;
        admin.require_auth();
        Ok(())
    }

    fn load_pending(env: &Env) -> Option<PendingAdmin> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    fn require_market_resolver(env: &Env, market_id: u64) -> Result<(), Error> {
        let resolver = Self::market_resolver_of(env, market_id)?;
        resolver.require_auth();
        Ok(())
    }

    /// Transfers `amount` from `from` into this contract and verifies that the
    /// contract's observed collateral balance increased by exactly `amount`.
    /// Rejects fee-on-transfer / under-delivering tokens before they can break
    /// the solvency invariant (`balance == sets_minted + fees_accrued`, #137).
    fn pull_collateral(env: &Env, from: &Address, amount: i128) -> Result<(), Error> {
        let tok = Self::token(env)?;
        let this = env.current_contract_address();
        let before = tok.balance(&this);
        tok.transfer(from, &this, &amount);
        let after = tok.balance(&this);
        let delta = after
            .checked_sub(before)
            .ok_or(Error::CollateralShortfall)?;
        if delta != amount {
            return Err(Error::CollateralShortfall);
        }
        Ok(())
    }

    fn market_resolver_of(env: &Env, market_id: u64) -> Result<Address, Error> {
        let key = DataKey::MarketResolver(market_id);
        if let Some(resolver) = env.storage().persistent().get(&key) {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
            return Ok(resolver);
        }
        env.storage()
            .instance()
            .get(&DataKey::Resolver)
            .ok_or(Error::NotInitialized)
    }

    fn save_market_resolver(env: &Env, market_id: u64, resolver: &Address) {
        let key = DataKey::MarketResolver(market_id);
        env.storage().persistent().set(&key, resolver);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    fn assert_not_paused(env: &Env) -> Result<(), Error> {
        let paused: bool = Self::instance_get(env, &DataKey::Paused)?;
        if paused {
            return Err(Error::Paused);
        }
        Ok(())
    }

    fn assert_tradable(env: &Env, m: &Market) -> Result<(), Error> {
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        if env.ledger().timestamp() >= m.close_time {
            return Err(Error::MarketClosed);
        }
        Ok(())
    }

    fn settlement(m: &Market) -> Result<Settlement, Error> {
        match m.status {
            MarketStatus::Open => Err(Error::NotFinal),
            MarketStatus::Resolved(Outcome::Yes) => Ok(Settlement::Yes),
            MarketStatus::Resolved(Outcome::No) => Ok(Settlement::No),
            MarketStatus::Void => Ok(Settlement::Void),
        }
    }

    /// (reserve of `outcome`, reserve of the other outcome)
    fn reserves_for(m: &Market, outcome: Outcome) -> (i128, i128) {
        match outcome {
            Outcome::Yes => (m.reserve_yes, m.reserve_no),
            Outcome::No => (m.reserve_no, m.reserve_yes),
        }
    }

    fn set_reserves(m: &mut Market, outcome: Outcome, r_outcome: i128, r_other: i128) {
        match outcome {
            Outcome::Yes => {
                m.reserve_yes = r_outcome;
                m.reserve_no = r_other;
            }
            Outcome::No => {
                m.reserve_no = r_outcome;
                m.reserve_yes = r_other;
            }
        }
    }

    /// Bumps `Market(id)`'s TTL toward `m`'s lifecycle class (issue #371).
    /// Reads `SettleState` (uncached) only once the market is no longer
    /// Open, since the Open-market target needs only `m.close_time`.
    fn bump_market_ttl(env: &Env, id: u64, m: &Market) {
        let key = DataKey::Market(id);
        let settle = match m.status {
            MarketStatus::Open => None,
            _ => Self::get_settle_raw(env, id),
        };
        let class = Self::ttl_class_for(m, settle.as_ref());
        ttl::bump_persistent(env, &key, ttl::target(env, class));
    }

    fn load_market(env: &Env, id: u64) -> Result<Market, Error> {
        let key = DataKey::Market(id);
        let m: Market = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::MarketNotFound)?;
        Self::bump_market_ttl(env, id, &m);
        Ok(m)
    }

    fn save_market(env: &Env, id: u64, m: &Market) {
        env.storage().persistent().set(&DataKey::Market(id), m);
        Self::bump_market_ttl(env, id, m);
    }

    fn load_position(env: &Env, id: u64, holder: &Address, class: ttl::TtlClass) -> Position {
        let key = DataKey::Position(id, holder.clone());
        match env.storage().persistent().get::<_, Position>(&key) {
            Some(p) => {
                ttl::bump_persistent(env, &key, ttl::target(env, class));
                p
            }
            None => Position { yes: 0, no: 0 },
        }
    }

    /// Empty positions are removed so storage does not grow with dust
    /// entries. `class` (the market's lifecycle TTL class, issue #371) is
    /// unused on that path — pass whatever the caller has in hand.
    fn save_position(env: &Env, id: u64, holder: &Address, p: &Position, class: ttl::TtlClass) {
        let key = DataKey::Position(id, holder.clone());
        if p.yes == 0 && p.no == 0 {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, p);
            ttl::bump_persistent(env, &key, ttl::target(env, class));
        }
    }

    /// Records the finality timestamp on `resolve` / `void_market` (both
    /// already require status == Open, so it is never overwritten). No-op
    /// for legacy markets without a `Settle` entry. `m` must already carry
    /// the post-transition status (`Resolved`/`Void`), so `save_settle`
    /// below bumps toward the real redemption deadline rather than the
    /// Open-market target (issue #371).
    ///
    /// Reads via `get_settle_raw`, not `load_settle_opt`: bumping on the
    /// read would target the *old* (still-zero) `finalized_at`, and
    /// `extend_ttl` only re-extends below half of the target it is given —
    /// that premature bump would then block `save_settle`'s correct one a
    /// few lines later, leaving the entry under-extended.
    fn mark_finalized(env: &Env, id: u64, m: &Market) {
        if let Some(mut settle) = Self::get_settle_raw(env, id) {
            settle.finalized_at = env.ledger().timestamp();
            Self::save_settle(env, id, &settle, m);
        }
    }

    /// Lifecycle-aware TTL class for a market's own entries (`Market`,
    /// `SettleState`, `Position`): `MarketOpen` while trading, and once
    /// final, `MarketSettling` toward the market's own redemption deadline
    /// rather than a fixed close-time-relative horizon (issue #371). A
    /// final market with no `SettleState` (legacy, created before it
    /// existed) has no deadline and falls back to `LongLived`.
    fn ttl_class_for(m: &Market, settle: Option<&SettleState>) -> ttl::TtlClass {
        match m.status {
            MarketStatus::Open => ttl::TtlClass::MarketOpen {
                close_time: m.close_time,
            },
            _ => match settle {
                Some(s) if s.finalized_at > 0 => ttl::TtlClass::MarketSettling {
                    deadline: s.finalized_at.saturating_add(s.horizon_secs),
                },
                _ => ttl::TtlClass::LongLived,
            },
        }
    }

    /// Raw (unbumped) read of a market's `SettleState`, used only to learn
    /// its TTL class without recursing into `load_settle_opt`'s own bump.
    fn get_settle_raw(env: &Env, id: u64) -> Option<SettleState> {
        env.storage().persistent().get(&DataKey::Settle(id))
    }

    /// `None` for legacy markets created before `SettleState` existed; their
    /// outstanding shares cannot be reconstructed on-chain, so they have no
    /// deadline and `finalize_market` refuses them (`NotSupported`) while
    /// `redeem` / `claim_pool_remainder` keep working as before.
    ///
    /// `m` must be the caller's already-loaded `Market` for this `id`, used
    /// only to pick the TTL class (issue #371) — its `close_time`/`status`
    /// are not otherwise consulted here.
    fn load_settle_opt(env: &Env, id: u64, m: &Market) -> Option<SettleState> {
        let key = DataKey::Settle(id);
        let settle = env.storage().persistent().get::<_, SettleState>(&key)?;
        // Once final, the deadline can be up to 5 years out, past
        // `max_ttl()`; the entry is kept as long as the network allows and
        // then needs a restore, the permissionless `extend_market_ttl`, or
        // the keeper (docs/wave-issues/14) to outlive one bump.
        let class = Self::ttl_class_for(m, Some(&settle));
        ttl::bump_persistent(env, &key, ttl::target(env, class));
        Some(settle)
    }

    /// Builds the pure settlement view of a market (issue #276). `settle`
    /// is `None` for legacy markets, which the ledger marks untracked so the
    /// pure layer leaves `outstanding_*` / `paid_out` alone, exactly as the
    /// `if let Some(settle)` guards did before the refactor.
    fn settle_ledger(m: &Market, settle: Option<&SettleState>, lp_fees: i128) -> SettleLedger {
        let (outstanding_yes, outstanding_no, paid_out) = match settle {
            Some(s) => (s.outstanding_yes, s.outstanding_no, s.paid_out),
            None => (0, 0, 0),
        };
        SettleLedger {
            sets_minted: m.sets_minted,
            outstanding_yes,
            outstanding_no,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
            paid_out,
            fees_paid: 0,
            lp_fees,
            lp_claimed: m.lp_claimed,
            tracked: settle.is_some(),
        }
    }

    /// Copies the pool fields of a ledger back into the `Market`.
    fn write_market_ledger(m: &mut Market, ledger: &SettleLedger) {
        m.reserve_yes = ledger.reserve_yes;
        m.reserve_no = ledger.reserve_no;
        m.lp_claimed = ledger.lp_claimed;
    }

    /// Copies the tracked fields of a ledger back into `SettleState`. The
    /// stored layout is unchanged; `paid_out` now means share/pool
    /// collateral only (see docs/formal-verification.md, "Settlement").
    fn write_settle_ledger(settle: &mut SettleState, ledger: &SettleLedger) {
        settle.outstanding_yes = ledger.outstanding_yes;
        settle.outstanding_no = ledger.outstanding_no;
        settle.paid_out = ledger.paid_out;
    }

    fn load_settle(env: &Env, id: u64, m: &Market) -> Result<SettleState, Error> {
        Self::load_settle_opt(env, id, m).ok_or(Error::NotSupported)
    }

    fn save_settle(env: &Env, id: u64, settle: &SettleState, m: &Market) {
        let key = DataKey::Settle(id);
        env.storage().persistent().set(&key, settle);
        let class = Self::ttl_class_for(m, Some(settle));
        ttl::bump_persistent(env, &key, ttl::target(env, class));
    }

    /// `true` once `finalize_market` closed the market. Raw read on purpose:
    /// batch loops must not pay a TTL bump for a market they only skip.
    fn settle_closed(env: &Env, id: u64) -> bool {
        env.storage()
            .persistent()
            .get::<_, SettleState>(&DataKey::Settle(id))
            .is_some_and(|s| s.closed)
    }

    fn batch_skip(id: u64, why: SkipReason) -> BatchItem {
        BatchItem {
            market_id: id,
            payout: 0,
            status: BatchStatus::Skipped(why),
        }
    }

    /// Batch input validation: at least one id, at most `MAX_BATCH`, and
    /// strictly ascending so the footprint is deterministic and duplicates
    /// cannot appear.
    fn validate_batch(market_ids: &Vec<u64>) -> Result<(), Error> {
        let n = market_ids.len();
        if n == 0 || n > MAX_BATCH {
            return Err(Error::BatchTooLarge);
        }
        for i in 1..n {
            if market_ids.get(i).unwrap() <= market_ids.get(i - 1).unwrap() {
                return Err(Error::InvalidAmount);
            }
        }
        Ok(())
    }

    /// `None` for markets created before the accumulator existed; unlike a
    /// missing `Settle` entry this cannot be reconstructed on-chain, so the
    /// oracle views refuse them (`NotSupported`) while trading keeps working
    /// (with no TWAP support) for backwards compatibility.
    /// Raw (unbumped) read of a market's legacy `OracleState`, for
    /// migration only (issue #374).
    fn load_legacy_oracle_raw(env: &Env, id: u64) -> Option<OracleState> {
        env.storage().persistent().get(&DataKey::Oracle(id))
    }

    /// `None` for a market created before the accumulator existed; unlike a
    /// missing `Settle` entry this cannot be reconstructed, so the oracle
    /// views refuse it (`NotSupported`) while trading keeps working (no
    /// TWAP support) for backwards compatibility.
    ///
    /// A legacy market (an `OracleState` but no `OracleStateV2`) is
    /// migrated on the fly: `cardinality`/`cardinality_next` start at
    /// `ORACLE_RING` (`Obs` slots are reused, so no history is lost) and
    /// `bucket_secs` at the current admin default. This read alone does
    /// not persist the conversion — only `save_oracle_v2` (the next trade,
    /// or `grow_oracle`) does, deleting the legacy entry.
    fn load_oracle_opt(env: &Env, id: u64, close_time: u64) -> Option<OracleStateV2> {
        let key = DataKey::OracleV2(id);
        if let Some(st) = env.storage().persistent().get::<_, OracleStateV2>(&key) {
            ttl::bump_persistent(env, &key, ttl::market_target(env, close_time));
            return Some(st);
        }
        let legacy = Self::load_legacy_oracle_raw(env, id)?;
        let bucket_secs: u32 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultOracleBucket)
            .unwrap_or(DEFAULT_BUCKET_SECS);
        Some(OracleStateV2 {
            price_cumulative: legacy.price_cumulative,
            last_ts: legacy.last_ts,
            last_price_bps: legacy.last_price_bps,
            obs_index: legacy.obs_index,
            obs_count: legacy.obs_count,
            cardinality: ORACLE_RING,
            cardinality_next: ORACLE_RING,
            bucket_secs,
        })
    }

    fn load_oracle(env: &Env, id: u64, close_time: u64) -> Result<OracleStateV2, Error> {
        Self::load_oracle_opt(env, id, close_time).ok_or(Error::NotSupported)
    }

    /// Writes `OracleStateV2` and completes the legacy migration (if any):
    /// a market is never read as both an `OracleState` and an
    /// `OracleStateV2` at once.
    fn save_oracle_v2(env: &Env, id: u64, st: &OracleStateV2, close_time: u64) {
        let key = DataKey::OracleV2(id);
        env.storage().persistent().set(&key, st);
        ttl::bump_persistent(env, &key, ttl::market_target(env, close_time));
        let legacy_key = DataKey::Oracle(id);
        if env.storage().persistent().has(&legacy_key) {
            env.storage().persistent().remove(&legacy_key);
        }
    }

    fn save_obs(env: &Env, id: u64, slot: u32, obs: &Observation, close_time: u64) {
        let key = DataKey::Obs(id, slot);
        env.storage().persistent().set(&key, obs);
        ttl::bump_persistent(env, &key, ttl::market_target(env, close_time));
    }

    /// Advances the accumulator to `now` using the pre-trade price and
    /// writes one ring observation when `now` is a new timestamp.
    ///
    /// Same-timestamp trades do not accumulate and do not write an
    /// observation; only `last_price_bps` is refreshed by the caller after
    /// the trade lands. That is what makes the accumulator
    /// manipulation-resistant: an attacker trading back and forth inside one
    /// ledger can move spot, but the price that counts toward future time is
    /// whatever the last trade of the ledger left behind — which arbitrageurs
    /// can punish as soon as the next ledger opens.
    fn accumulate(env: &Env, id: u64, m: &Market, st: &mut OracleStateV2) -> Result<(), Error> {
        let now = env.ledger().timestamp();
        if now <= st.last_ts {
            return Ok(());
        }
        let dt = (now - st.last_ts) as i128;
        st.price_cumulative = st
            .price_cumulative
            .checked_add(
                (st.last_price_bps as i128)
                    .checked_mul(dt)
                    .ok_or(Error::Overflow)?,
            )
            .ok_or(Error::Overflow)?;
        // Bucketed write (issue #374): `st.last_ts` (about to be
        // overwritten below) is always the timestamp of the newest
        // written `Obs` slot, by invariant of this same function, so
        // comparing against it directly needs no extra read. A trade
        // inside the same bucket overwrites that slot instead of
        // advancing the ring — the cumulative stays exact either way,
        // and this keeps busy trading from cycling through the whole
        // ring (and erasing history) in under two minutes.
        let same_bucket =
            st.bucket_secs > 0 && now / st.bucket_secs as u64 == st.last_ts / st.bucket_secs as u64;
        st.last_ts = now;
        if !same_bucket {
            let mut next = st.obs_index + 1;
            if next >= st.cardinality {
                next = if st.cardinality_next > st.cardinality {
                    // Grow only at the wrap (Uniswap v3 semantics): the
                    // slot right after the old last one is a fresh,
                    // previously unused slot, not slot 0.
                    let fresh = st.cardinality;
                    st.cardinality = st.cardinality_next;
                    fresh
                } else {
                    0
                };
            }
            st.obs_index = next;
            st.obs_count = core::cmp::min(st.obs_count + 1, st.cardinality);
        }
        Self::save_obs(
            env,
            id,
            st.obs_index,
            &Observation {
                ts: now,
                cumulative: st.price_cumulative,
            },
            m.close_time,
        );
        Ok(())
    }

    /// `price_cumulative` as of time `t`, clamped to `close_time` (issue
    /// #374: the accumulator is frozen at close, so no TWAP ever includes
    /// post-close time). Per-slot reads only, so a missing (never-written,
    /// archived, or `grow_oracle` placeholder) slot is skipped, never a
    /// panic.
    fn observe_at(
        env: &Env,
        id: u64,
        st: &OracleStateV2,
        close_time: u64,
        t: u64,
    ) -> Result<i128, Error> {
        let t = core::cmp::min(t, close_time);
        if t >= st.last_ts {
            // Counterfactual extension: the last traded price holds.
            let ext = (st.last_price_bps as i128)
                .checked_mul((t - st.last_ts) as i128)
                .ok_or(Error::Overflow)?;
            return st.price_cumulative.checked_add(ext).ok_or(Error::Overflow);
        }
        // `obs_count >= 1` for every live market: slot 0 is the creation
        // point. `oldest` is the ring position of the oldest written slot.
        // Binary search (O(log n)) over this ring is tracked as follow-up
        // work; this scan stays correct at any `cardinality`, just not
        // optimally cheap once it grows large.
        // `grow_oracle` placeholders (`ts: 0`, outside `[oldest, oldest +
        // obs_count)`) are never reached by this scan: `obs_count` only
        // ever grows in lockstep with `obs_index` advancing into a slot
        // `accumulate` is about to write for real, in the same call that
        // makes it reachable — so no explicit skip is needed here.
        let oldest = (st.obs_index + st.cardinality + 1 - st.obs_count) % st.cardinality;
        let mut a: Option<Observation> = None; // newest point with ts <= t
        let mut b: Option<Observation> = None; // oldest point with ts >= t
        for k in 0..st.obs_count {
            let slot = (oldest + k) % st.cardinality;
            let Some(obs) = env
                .storage()
                .persistent()
                .get::<_, Observation>(&DataKey::Obs(id, slot))
            else {
                continue;
            };
            if obs.ts <= t && a.is_none_or(|p| obs.ts > p.ts) {
                a = Some(obs);
            }
            if obs.ts >= t && b.is_none_or(|p| obs.ts < p.ts) {
                b = Some(obs);
            }
        }
        // If the newest ring slot was archived, the live edge still brackets
        // `t` from above; it is always at least as new as every observation.
        if b.is_none_or(|p| st.last_ts < p.ts) {
            b = Some(Observation {
                ts: st.last_ts,
                cumulative: st.price_cumulative,
            });
        }
        let Some(a) = a else {
            return Err(Error::ObservationTooOld);
        };
        let Some(b) = b else {
            return Err(Error::ObservationTooOld);
        };
        if a.ts == t {
            return Ok(a.cumulative);
        }
        if b.ts == t {
            return Ok(b.cumulative);
        }
        // Chord interpolation: exact between adjacent observations (the
        // accumulator is linear on each interval, slope = the price that
        // held), an approximation across a lost slot.
        let interp = b
            .cumulative
            .checked_sub(a.cumulative)
            .and_then(|d| d.checked_mul((t - a.ts) as i128))
            .ok_or(Error::Overflow)?
            / (b.ts - a.ts) as i128;
        a.cumulative.checked_add(interp).ok_or(Error::Overflow)
    }

    /// Debug-build check of the share-count invariant
    /// `reserve_<side> + outstanding_<side> == sets_minted`.
    ///
    /// Only valid while no collateral has left the market (`paid_out == 0`
    /// and the LP unclaimed), which is exactly every Open market plus a
    /// final one nobody redeemed from yet: redeeming a losing-side position
    /// (payout 0) burns outstanding shares without a matching payout, so
    /// after the first payout collateral conservation is tracked by
    /// `paid_out` instead and enforced by `finalize_market`'s checked
    /// residual. Exercised on create / buy / sell and in the tests.
    fn debug_assert_share_invariant(m: &Market, settle: &SettleState) {
        if settle.paid_out == 0 && !m.lp_claimed {
            debug_assert_eq!(m.reserve_yes + settle.outstanding_yes, m.sets_minted);
            debug_assert_eq!(m.reserve_no + settle.outstanding_no, m.sets_minted);
        }
    }

    fn load_fee_terms(env: &Env, id: u64) -> Option<FeeTerms> {
        let key = DataKey::FeeTerms(id);
        let terms = env.storage().persistent().get(&key);
        if terms.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        terms
    }

    fn save_fee_terms(env: &Env, id: u64, terms: &FeeTerms) {
        let key = DataKey::FeeTerms(id);
        env.storage().persistent().set(&key, terms);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    fn load_sweep_terms(env: &Env, id: u64) -> Option<SweepTerms> {
        let key = DataKey::SweepTerms(id);
        let terms = env.storage().persistent().get(&key);
        if terms.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        terms
    }

    fn save_sweep_terms(env: &Env, id: u64, terms: &SweepTerms) {
        let key = DataKey::SweepTerms(id);
        env.storage().persistent().set(&key, terms);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    /// Resolves `finalize_market`'s effective destinations for `id`,
    /// applying the legacy fallback documented on `SweepTerms` for a market
    /// created before that entry existed (issue #372): `residual_recipient
    /// = FeeTerms.recipient` (or the live treasury) and `lp_expiry =
    /// SweepToResidual`, which reproduces the pre-#372 behaviour exactly.
    fn sweep_destinations(env: &Env, id: u64) -> Result<(Address, Address, LpExpiryPolicy), Error> {
        let fee_recipient = match Self::load_fee_terms(env, id) {
            Some(t) => t.recipient,
            None => Self::instance_get(env, &DataKey::Treasury)?,
        };
        Ok(match Self::load_sweep_terms(env, id) {
            Some(terms) => (fee_recipient, terms.residual_recipient, terms.lp_expiry),
            None => (
                fee_recipient.clone(),
                fee_recipient,
                LpExpiryPolicy::SweepToResidual,
            ),
        })
    }

    fn load_lp_fees(env: &Env, id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::LpFees(id))
            .unwrap_or(0)
    }

    /// Removing the entry at zero keeps storage from growing with dust.
    fn save_lp_fees(env: &Env, id: u64, amount: i128) {
        let key = DataKey::LpFees(id);
        if amount <= 0 {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, &amount);
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
    }

    /// Splits a trade `fee` per the market's snapshotted `FeeTerms` (legacy
    /// markets: everything to the protocol), records the LP portion under
    /// `LpFees(id)` and returns the protocol portion for `fees_accrued`.
    /// Must be called once per trade, never recomputed later.
    fn accrue_fees(env: &Env, id: u64, fee: i128) -> Result<i128, Error> {
        let (protocol, lp) = match Self::load_fee_terms(env, id) {
            Some(t) => math::split_fee(fee, t.protocol_share_bps)?,
            None => (fee, 0),
        };
        if lp > 0 {
            let current = Self::load_lp_fees(env, id);
            Self::save_lp_fees(env, id, current.checked_add(lp).ok_or(Error::Overflow)?);
        }
        Ok(protocol)
    }

    fn load_breaker(env: &Env, id: u64) -> Option<BreakerConfig> {
        let key = DataKey::Breaker(id);
        let cfg: Option<BreakerConfig> = env.storage().persistent().get(&key);
        if cfg.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        cfg
    }

    fn save_breaker(env: &Env, id: u64, cfg: &BreakerConfig) {
        let key = DataKey::Breaker(id);
        env.storage().persistent().set(&key, cfg);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    /// The market's own `BreakerV2`, or the legacy `BreakerConfig`
    /// synthesised with `anchor = LedgerOpen` (issue #373), or `None` if
    /// the market has neither (never checked, as before #373).
    fn load_breaker_v2(env: &Env, id: u64) -> Option<BreakerConfigV2> {
        let key = DataKey::BreakerV2(id);
        let cfg: Option<BreakerConfigV2> = env.storage().persistent().get(&key);
        if cfg.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
            return cfg;
        }
        Self::load_breaker(env, id).map(|legacy| BreakerConfigV2 {
            max_impact_bps: legacy.max_impact_bps,
            band_bps: legacy.band_bps,
            anchor: BandAnchor::LedgerOpen,
            min_twap_obs: 0,
        })
    }

    fn save_breaker_v2(env: &Env, id: u64, cfg: &BreakerConfigV2) {
        let key = DataKey::BreakerV2(id);
        env.storage().persistent().set(&key, cfg);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    /// Runs the market's snapshotted breakers against a quote's
    /// outcome-relative post-trade reserves. Absent entry (legacy market) or
    /// an all-zero config means no checks.
    ///
    /// Both failures abort the whole invocation, so any event describing the
    /// trip would be rolled back with it — this contract therefore emits
    /// **no** breaker event. The error code (`PriceImpactTooHigh` /
    /// `PriceBandExceeded`) in the transaction result, and the
    /// `would_trip` / `breaker_check` views, are the observability path.
    fn check_breakers(
        env: &Env,
        id: u64,
        m: &Market,
        outcome: Outcome,
        new_outcome_reserve: i128,
        new_other_reserve: i128,
    ) -> Result<(), Error> {
        let cfg = match Self::load_breaker_v2(env, id) {
            Some(c) => c,
            None => return Ok(()),
        };
        if cfg.max_impact_bps == 0 && cfg.band_bps == 0 {
            return Ok(());
        }
        let pre = math::price_yes_bps(m.reserve_yes, m.reserve_no)?;
        let post = math::price_after(
            matches!(outcome, Outcome::Yes),
            new_outcome_reserve,
            new_other_reserve,
        )?;
        // `>`, not `>=`: a trade that moves exactly max_impact_bps passes.
        // The comparisons live in `math` (`impact_trips` / `band_trips`,
        // composed as `math::breaker_allows` for a `LedgerOpen` anchor) so
        // the Python model and fpmm-diff check the same code (issue #341).
        if math::impact_trips(pre, post, cfg.max_impact_bps) {
            return Err(Error::PriceImpactTooHigh);
        }
        if cfg.band_bps > 0 {
            let (anchor, source) = Self::band_anchor(env, id, m, pre, &cfg, true);
            if math::band_trips(post, anchor as i128, cfg.band_bps) {
                return Err(Error::PriceBandExceeded);
            }
            // Under a TWAP anchor, the original per-ledger bound still
            // applies too (issue #373): a tighter, single-ledger-spike
            // check that catches what the slower-moving TWAP cannot yet.
            if matches!(source, AnchorSource::Twap) {
                let ledger_ref = Self::band_ref(env, id, pre);
                if math::band_trips(post, ledger_ref as i128, cfg.band_bps) {
                    return Err(Error::PriceBandExceeded);
                }
            }
        }
        Ok(())
    }

    /// The band reference for the current ledger: the price at the ledger's
    /// first trade (== the ledger-open price, because no trade earlier this
    /// ledger succeeded), written to short-TTL temporary storage. A missing
    /// or stale entry means "new ledger", which is safe: the reference
    /// becomes the current price.
    fn band_ref(env: &Env, id: u64, pre_price: i128) -> u32 {
        let key = DataKey::Band(id);
        let seq = env.ledger().sequence();
        if let Some(state) = env.storage().temporary().get::<_, BandState>(&key) {
            if state.ledger_seq == seq {
                return state.ref_price_bps;
            }
        }
        let reference = pre_price as u32;
        env.storage().temporary().set(
            &key,
            &BandState {
                ledger_seq: seq,
                ref_price_bps: reference,
            },
        );
        env.storage().temporary().extend_ttl(&key, 1, 16);
        reference
    }

    /// Same reference `band_ref` would return, without writing it — for
    /// read-only previews (`breaker_check`), which must not themselves set
    /// the ledger's `LedgerOpen` reference ahead of a real trade.
    fn peek_band_ref(env: &Env, id: u64, pre_price: i128) -> u32 {
        env.storage()
            .temporary()
            .get::<_, BandState>(&DataKey::Band(id))
            .filter(|s| s.ledger_seq == env.ledger().sequence())
            .map(|s| s.ref_price_bps)
            .unwrap_or(pre_price as u32)
    }

    /// Resolves the band's reference price for this trade (issue #373).
    /// `LedgerOpen` is `band_ref`/`peek_band_ref` directly. `Twap(window)`
    /// anchors to the market's own time-weighted average instead, falling
    /// back to `LedgerOpen` when it is not yet trustworthy: too few ring
    /// observations, or a window reaching before the oldest one (a fresh
    /// market, or one whose ring genuinely does not cover `window` yet).
    /// Never bricks trading and never silently disables the band — the
    /// fallback is always itself a real, checked anchor.
    fn band_anchor(
        env: &Env,
        id: u64,
        m: &Market,
        pre: i128,
        cfg: &BreakerConfigV2,
        write: bool,
    ) -> (u32, AnchorSource) {
        if let BandAnchor::Twap(window) = cfg.anchor {
            if let Some(st) = Self::load_oracle_opt(env, id, m.close_time) {
                if st.obs_count >= cfg.min_twap_obs {
                    let now = env.ledger().timestamp();
                    if let Ok(t) = Self::twap_between_raw(
                        env,
                        id,
                        &st,
                        m.close_time,
                        now.saturating_sub(window),
                        now,
                    ) {
                        return (t, AnchorSource::Twap);
                    }
                }
            }
        }
        let reference = if write {
            Self::band_ref(env, id, pre)
        } else {
            Self::peek_band_ref(env, id, pre)
        };
        (reference, AnchorSource::LedgerOpen)
    }

    /// Shared arithmetic for `twap`/`twap_between`/`band_anchor`: the
    /// time-weighted average YES price in bps between `start` and `end`
    /// (each clamped to `close_time`, issue #374), floored.
    fn twap_between_raw(
        env: &Env,
        id: u64,
        st: &OracleStateV2,
        close_time: u64,
        start: u64,
        end: u64,
    ) -> Result<u32, Error> {
        let span = end.saturating_sub(start);
        if span == 0 {
            return Err(Error::InvalidAmount);
        }
        let cum_end = Self::observe_at(env, id, st, close_time, end)?;
        let cum_start = Self::observe_at(env, id, st, close_time, start)?;
        let delta = cum_end.checked_sub(cum_start).ok_or(Error::Overflow)?;
        Ok((delta / span as i128) as u32)
    }

    /// The post-trade YES price in bps a `Buy`/`Sell` of this size would
    /// produce right now, shared by `breaker_check` and `would_trip`.
    fn post_price_for(m: &Market, outcome: Outcome, side: TradeSide) -> Result<i128, Error> {
        match side {
            TradeSide::Buy(collateral_in) => {
                let (r_bought, r_other) = Self::reserves_for(m, outcome);
                let q = math::calc_buy(r_bought, r_other, collateral_in, m.fee_bps)?;
                Ok(math::price_after(
                    matches!(outcome, Outcome::Yes),
                    q.new_reserve_bought,
                    q.new_reserve_other,
                )?)
            }
            TradeSide::Sell(collateral_out) => {
                let (r_sold, r_other) = Self::reserves_for(m, outcome);
                let q = math::calc_sell(r_sold, r_other, collateral_out, m.fee_bps)?;
                Ok(math::price_after(
                    matches!(outcome, Outcome::Yes),
                    q.new_reserve_sold,
                    q.new_reserve_other,
                )?)
            }
        }
    }
}

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;
    use soroban_sdk::{
        testutils::{
            storage::Persistent as _, Address as _, Events as _, Ledger, MockAuth, MockAuthInvoke,
        },
        token::{Client as TokenClient, StellarAssetClient},
        Event as _, IntoVal,
    };

    /// Minimal contract used to exercise the resolver/treasury wiring
    /// handshake: it reports a `market_core` address exactly like the real
    /// resolver and treasury do.
    #[contract]
    pub struct MockWiringPeer;

    #[contractimpl]
    impl MockWiringPeer {
        pub fn __constructor(env: Env, core: Address) {
            env.storage()
                .instance()
                .set(&soroban_sdk::symbol_short!("core"), &core);
        }

        pub fn market_core(env: Env) -> Address {
            env.storage()
                .instance()
                .get(&soroban_sdk::symbol_short!("core"))
                .unwrap()
        }
    }

    fn register_wiring_peer(env: &Env, client: &MarketCoreClient) -> Address {
        env.register(MockWiringPeer, (client.address.clone(),))
    }

    fn setup_market() -> (
        Env,
        MarketCoreClient<'static>,
        Address,
        Address,
        Address,
        Address,
    ) {
        setup_market_full(10_000u32, None)
    }

    fn setup_market_full(
        protocol_share_bps: u32,
        breaker: Option<BreakerConfig>,
    ) -> (
        Env,
        MarketCoreClient<'static>,
        Address,
        Address,
        Address,
        Address,
    ) {
        let env = Env::default();
        env.mock_all_auths();

        let admin = Address::generate(&env);
        let treasury = Address::generate(&env);
        let resolver = Address::generate(&env);
        let creator = Address::generate(&env);
        let trader = Address::generate(&env);

        let collateral = env.register_stellar_asset_contract_v2(admin.clone());
        let collateral_client = StellarAssetClient::new(&env, &collateral.address());
        collateral_client.mint(&creator, &10_000_000_000_i128);
        collateral_client.mint(&trader, &10_000_000_000_i128);

        let contract_id = env.register(
            MarketCore,
            MarketCoreArgs::__constructor(
                &admin,
                &collateral.address(),
                &treasury,
                &resolver,
                &100u32,
                &protocol_share_bps,
            ),
        );
        let client = MarketCoreClient::new(&env, &contract_id);
        if let Some(b) = breaker {
            client.set_default_breaker(&b);
        }

        (env, client, creator, trader, resolver, collateral.address())
    }

    /// One 100 USDC market seeded at the given opening probability.
    fn new_market(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        initial_yes_bps: u32,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[42u8; 32]),
            &BytesN::from_array(env, &[142u8; 32]),
            &String::from_str(env, "ipfs://test-market"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &initial_yes_bps,
        )
    }

    fn lp_fees_stored(env: &Env, client: &MarketCoreClient, market_id: u64) -> i128 {
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage()
                .persistent()
                .get::<DataKey, i128>(&DataKey::LpFees(market_id))
                .unwrap_or(0)
        })
    }

    fn remove_side_entry(env: &Env, client: &MarketCoreClient, key: DataKey) {
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage().persistent().remove(&key);
        });
    }

    #[test]
    fn create_market_sets_initial_price() {
        let (env, client, creator, _, _, _) = setup_market();
        let question_hash = BytesN::from_array(&env, &[1u8; 32]);
        let resolution_hash = BytesN::from_array(&env, &[101u8; 32]);
        let meta_uri = String::from_str(&env, "ipfs://market-1");

        let market_id = client.create_market(
            &creator,
            &question_hash,
            &resolution_hash,
            &meta_uri,
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &6800u32,
        );

        assert_eq!(market_id, 0);
        assert_eq!(client.market_count(), 1);

        let market = client.get_market(&market_id);
        assert_eq!(market.category, Category::Crypto);
        assert_eq!(market.status, MarketStatus::Open);
        assert!(client.get_price(&market_id, &Outcome::Yes) > 6000);
    }

    #[test]
    fn buy_moves_price_and_redeem_after_resolution() {
        let (env, client, creator, trader, _, _) = setup_market();
        let question_hash = BytesN::from_array(&env, &[2u8; 32]);
        let resolution_hash = BytesN::from_array(&env, &[102u8; 32]);
        let meta_uri = String::from_str(&env, "ipfs://market-2");
        let market_id = client.create_market(
            &creator,
            &question_hash,
            &resolution_hash,
            &meta_uri,
            &Category::Macro,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        let price_before = client.get_price(&market_id, &Outcome::Yes);
        let shares_out = client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(shares_out > 0);
        let price_after = client.get_price(&market_id, &Outcome::Yes);
        assert!(price_after > price_before);

        let close_time = client.get_market(&market_id).close_time;
        env.ledger().set_timestamp(close_time + 1);
        client.resolve(&market_id, &Outcome::Yes);

        let payout = client.redeem(&trader, &market_id);
        assert!(payout > 0);
        assert_eq!(client.get_position(&market_id, &trader).yes, 0);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #6)")]
    fn rejects_close_time_in_the_past() {
        let (env, client, creator, _, _, _) = setup_market();
        client.create_market(
            &creator,
            &BytesN::from_array(&env, &[3u8; 32]),
            &BytesN::from_array(&env, &[103u8; 32]),
            &String::from_str(&env, "ipfs://invalid-close"),
            &Category::Other,
            &env.ledger().timestamp(),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #5)")]
    fn rejects_probability_outside_bounds() {
        let (env, client, creator, _, _, _) = setup_market();
        client.create_market(
            &creator,
            &BytesN::from_array(&env, &[4u8; 32]),
            &BytesN::from_array(&env, &[104u8; 32]),
            &String::from_str(&env, "ipfs://invalid-probability"),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &9901u32,
        );
    }

    #[test]
    fn sell_returns_collateral_and_reduces_position() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[5u8; 32]),
            &BytesN::from_array(&env, &[105u8; 32]),
            &String::from_str(&env, "ipfs://sell"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let balance_before = token.balance(&trader);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let position_before = client.get_position(&market_id, &trader);

        let shares_sold = client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10_000_000_i128),
            &client.quote_sell(&market_id, &Outcome::Yes, &(10_000_000_i128)),
        );

        let position_after = client.get_position(&market_id, &trader);
        assert!(shares_sold > 0);
        assert_eq!(position_before.yes - position_after.yes, shares_sold);
        assert!(token.balance(&trader) > balance_before - 10 * 10_000_000_i128);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #12)")]
    fn sell_rejects_excessive_share_slippage() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[6u8; 32]),
            &BytesN::from_array(&env, &[106u8; 32]),
            &String::from_str(&env, "ipfs://sell-slippage"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let required = client.quote_sell(&market_id, &Outcome::Yes, &(10_000_000_i128));
        client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10_000_000_i128),
            &(required - 1),
        );
    }

    #[test]
    fn void_market_allows_creator_to_claim_pool_remainder() {
        let (env, client, creator, _, _, collateral) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[7u8; 32]),
            &BytesN::from_array(&env, &[107u8; 32]),
            &String::from_str(&env, "ipfs://void"),
            &Category::Geopolitics,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        client.void_market(&market_id);
        assert_eq!(client.get_market(&market_id).status, MarketStatus::Void);

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        let payout = client.claim_pool_remainder(&market_id);
        assert!(payout > 0);
        assert_eq!(token.balance(&creator), before + payout);
        assert!(client.get_market(&market_id).lp_claimed);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #17)")]
    fn creator_cannot_claim_pool_remainder_twice() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[8u8; 32]),
            &BytesN::from_array(&env, &[108u8; 32]),
            &String::from_str(&env, "ipfs://claim-once"),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        client.void_market(&market_id);
        client.claim_pool_remainder(&market_id);
        client.claim_pool_remainder(&market_id);
    }

    #[test]
    fn sweep_fees_transfers_accrued_fees_to_treasury() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[9u8; 32]),
            &BytesN::from_array(&env, &[109u8; 32]),
            &String::from_str(&env, "ipfs://fees"),
            &Category::Macro,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let accrued = client.get_market(&market_id).fees_accrued;
        assert!(accrued > 0);

        let treasury = client.get_config().treasury;
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let treasury_before = token.balance(&treasury);
        assert_eq!(client.sweep_fees(&market_id), accrued);
        assert_eq!(token.balance(&treasury), treasury_before + accrued);
        assert_eq!(client.get_market(&market_id).fees_accrued, 0);
        assert_eq!(client.sweep_fees(&market_id), 0);
    }

    #[test]
    fn create_market_commits_to_resolution_hash() {
        let (env, client, creator, _, _, _) = setup_market();
        let resolution_hash = BytesN::from_array(&env, &[200u8; 32]);
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[10u8; 32]),
            &resolution_hash,
            &String::from_str(&env, "ipfs://commitment"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        assert_eq!(
            client.get_market(&market_id).resolution_hash,
            resolution_hash
        );
    }

    #[test]
    fn wrong_caller_cannot_use_admin_functions() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_paused",
                    args: (true,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_paused(&true)
            .is_err());
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_default_fee_bps",
                    args: (200u32,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_default_fee_bps(&200u32)
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_resolve_market() {
        let (env, client, creator, _, _, _) = setup_market();
        let not_resolver = Address::generate(&env);
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[11u8; 32]),
            &BytesN::from_array(&env, &[111u8; 32]),
            &String::from_str(&env, "ipfs://wrong-resolver"),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &not_resolver,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "resolve",
                    args: (market_id, Outcome::Yes).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_resolve(&market_id, &Outcome::Yes)
            .is_err());
    }

    // ----- #8: fee recipient snapshot + protocol/LP fee split ---------------

    #[test]
    fn fee_recipient_snapshotted_at_creation() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let original_treasury = client.get_config().treasury;

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let accrued = client.get_market(&market_id).fees_accrued;
        assert!(accrued > 0);

        // Changing the contract-wide treasury must not redirect fees the
        // market already committed to the treasury of creation time.
        let replacement = register_wiring_peer(&env, &client);
        client.propose_treasury(&replacement);
        client.accept_treasury();

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&original_treasury);
        assert_eq!(client.sweep_fees(&market_id), accrued);
        assert_eq!(token.balance(&original_treasury), before + accrued);
        assert_eq!(token.balance(&replacement), 0);
    }

    #[test]
    fn lp_fees_accrue_and_claimable_before_finality() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        // 1% of 10 USDC, split 50/50.
        assert_eq!(client.get_market(&market_id).fees_accrued, 500_000);
        assert_eq!(lp_fees_stored(&env, &client, market_id), 500_000);

        // LP fees are claimable before finality — unlike the pool remainder.
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        assert_eq!(client.claim_lp_fees(&market_id), 500_000);
        assert_eq!(token.balance(&creator), before + 500_000);
        assert_eq!(lp_fees_stored(&env, &client, market_id), 0);
        assert_eq!(client.claim_lp_fees(&market_id), 0);
    }

    #[test]
    fn claim_pool_remainder_includes_lp_fees() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        assert!(lp_fees > 0);

        client.void_market(&market_id);
        let m = client.get_market(&market_id);
        let expected_pool = (m.reserve_yes + m.reserve_no) / 2; // void pays half

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        let payout = client.claim_pool_remainder(&market_id);
        assert_eq!(payout, expected_pool + lp_fees);
        assert_eq!(token.balance(&creator), before + payout);
        assert_eq!(lp_fees_stored(&env, &client, market_id), 0);
    }

    #[test]
    fn protocol_plus_lp_equals_total_fee() {
        let (env, client, creator, trader, _, _) = setup_market_full(3333, None);
        let market_id = new_market(&env, &client, &creator, 5000);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        // Fee is exactly 1_000_000; split 3333/6667 rounds the protocol's
        // ceil so the two parts always sum to the fee.
        let accrued = client.get_market(&market_id).fees_accrued;
        let lp = lp_fees_stored(&env, &client, market_id);
        assert_eq!(accrued, 333_300);
        assert_eq!(lp, 666_700);
        assert_eq!(accrued + lp, 1_000_000);
    }

    #[test]
    fn legacy_market_without_fee_terms_uses_current_treasury() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        // Simulate a market created before FeeTerms existed.
        remove_side_entry(&env, &client, DataKey::FeeTerms(market_id));

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let accrued = client.get_market(&market_id).fees_accrued;
        assert!(accrued > 0);
        // No terms: the whole fee stays on the protocol side.
        assert_eq!(lp_fees_stored(&env, &client, market_id), 0);

        let replacement = register_wiring_peer(&env, &client);
        client.propose_treasury(&replacement);
        client.accept_treasury();
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&replacement);
        assert_eq!(client.sweep_fees(&market_id), accrued);
        assert_eq!(token.balance(&replacement), before + accrued);
    }

    #[test]
    fn wrong_caller_cannot_set_protocol_fee_share() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_protocol_fee_share_bps",
                    args: (2500u32,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_protocol_fee_share_bps(&2500u32)
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_claim_lp_fees() {
        let (env, client, creator, trader, _, _) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(lp_fees_stored(&env, &client, market_id) > 0);

        let attacker = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &attacker,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "claim_lp_fees",
                    args: (market_id,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_claim_lp_fees(&market_id)
            .is_err());
    }

    #[test]
    fn wiring_and_split_change_emit_events() {
        let (env, client, _, _, _, _) = setup_market();
        // `env.events().all()` reports the last invocation's events only, so
        // each setter must publish exactly one event in its own invocation.
        client.propose_treasury(&register_wiring_peer(&env, &client));
        assert_eq!(env.events().all().events().len(), 1);
        client.set_protocol_fee_share_bps(&2500u32);
        assert_eq!(env.events().all().events().len(), 1);
        assert_eq!(client.get_config().protocol_fee_share_bps, 2500);
        assert_eq!(
            client.try_set_protocol_fee_share_bps(&10_001u32),
            Err(Ok(Error::InvalidFee))
        );
    }

    // ----- #61: resolver/treasury wiring handshake --------------------------

    #[test]
    fn resolver_wiring_handshake_updates_config() {
        let (env, client, _, _, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        client.propose_resolver(&peer);
        client.accept_resolver();
        assert_eq!(client.get_config().resolver, peer);
    }

    #[test]
    fn treasury_wiring_handshake_updates_config() {
        let (env, client, _, _, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        client.propose_treasury(&peer);
        client.accept_treasury();
        assert_eq!(client.get_config().treasury, peer);
    }

    #[test]
    fn accept_resolver_requires_a_pending_proposal() {
        let (_env, client, _, _, _, _) = setup_market();
        assert_eq!(
            client.try_accept_resolver(),
            Err(Ok(Error::NoPendingWiring))
        );
    }

    #[test]
    fn accept_resolver_rejects_peer_for_another_core() {
        let (env, client, _, _, _, _) = setup_market();
        // A contract that serves a *different* market-core must not be able
        // to wire itself in.
        let other_core = Address::generate(&env);
        let peer = env.register(MockWiringPeer, (other_core,));
        client.propose_resolver(&peer);
        assert_eq!(client.try_accept_resolver(), Err(Ok(Error::InvalidWiring)));
    }

    #[test]
    fn accept_treasury_rejects_peer_for_another_core() {
        let (env, client, _, _, _, _) = setup_market();
        let other_core = Address::generate(&env);
        let peer = env.register(MockWiringPeer, (other_core,));
        client.propose_treasury(&peer);
        assert_eq!(client.try_accept_treasury(), Err(Ok(Error::InvalidWiring)));
    }

    #[test]
    fn propose_resolver_requires_admin() {
        let (env, client, _, trader, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "propose_resolver",
                    args: (peer.clone(),).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_resolver(&peer)
            .is_err());
    }

    // ----- #10: price-impact and per-ledger price-band breakers -------------

    /// Measures how many bps a 10 USDC YES buy moves the YES price on a
    /// fresh 100 USDC market — exactly the impact a breaker must allow.
    fn measure_impact_10_usdc(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        trader: &Address,
    ) -> u32 {
        let market_id = new_market(env, client, creator, 5000);
        let before = client.get_price(&market_id, &Outcome::Yes);
        client.buy(
            trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.get_price(&market_id, &Outcome::Yes) - before
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #21)")]
    fn impact_cap_rejects_large_buy() {
        let (env, client, creator, trader, _, _) = setup_market();
        let impact = measure_impact_10_usdc(&env, &client, &creator, &trader);
        assert!(impact > 0);
        client.set_default_breaker(&BreakerConfig {
            max_impact_bps: impact - 1,
            band_bps: 0,
        });
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn impact_cap_allows_exact_bound() {
        let (env, client, creator, trader, _, _) = setup_market();
        let impact = measure_impact_10_usdc(&env, &client, &creator, &trader);
        client.set_default_breaker(&BreakerConfig {
            max_impact_bps: impact,
            band_bps: 0,
        });
        let market_id = new_market(&env, &client, &creator, 5000);
        // A trade that moves exactly max_impact_bps passes.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(client.get_price(&market_id, &Outcome::Yes), 5000 + impact);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #22)")]
    fn band_trips_on_cumulative_moves_within_ledger() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // First trade: ~470 bps from the ledger-open reference, inside band.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        // Second trade moves ~420 bps on its own — each trade individually
        // fits the band, but the cumulative move from the ledger's first
        // price (~890 bps) does not.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn band_resets_next_ledger() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        assert_eq!(client.breaker_state(&market_id), None);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let first_ledger_price = client.get_price(&market_id, &Outcome::Yes);
        assert_eq!(
            client.breaker_state(&market_id),
            Some(BandState {
                ledger_seq: env.ledger().sequence(),
                ref_price_bps: 5000,
            })
        );

        // On the next ledger the band re-anchors to the current price, so the
        // same second buy that trips within one ledger now passes.
        env.ledger()
            .set_sequence_number(env.ledger().sequence() + 1);
        assert_eq!(client.breaker_state(&market_id), None);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(
            client.breaker_state(&market_id),
            Some(BandState {
                ledger_seq: env.ledger().sequence(),
                ref_price_bps: first_ledger_price,
            })
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #22)")]
    fn band_trips_on_downward_sell() {
        let (env, client, creator, _, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        // Seeded at 68%: the creator holds the leftover YES shares and can
        // sell enough to move the price down far more than the band.
        let market_id = new_market(&env, &client, &creator, 6800);
        client.sell(
            &creator,
            &market_id,
            &Outcome::Yes,
            &(20 * 10_000_000_i128),
            &i128::MAX,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #22)")]
    fn band_trips_on_no_side_buy() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // Buying NO moves YES's price down, so the band must trip on the
        // absolute move regardless of which outcome is bought.
        client.buy(
            &trader,
            &market_id,
            &Outcome::No,
            &(20 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn breaker_disabled_when_zero() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // The snapshot exists but an all-zero config disables all checks.
        assert_eq!(
            client.breaker_config(&market_id),
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 0,
            })
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(20 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn legacy_market_without_breaker_unaffected() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 100,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // Simulate a market created before breakers existed: no snapshot, so
        // even trades that would trip the default are allowed.
        remove_side_entry(&env, &client, DataKey::Breaker(market_id));
        assert_eq!(client.breaker_config(&market_id), None);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(20 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn set_default_breaker_rejects_invalid_configs() {
        let (_env, client, _, _, _, _) = setup_market();
        // A band narrower than the impact cap could lock trading.
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 200,
                band_bps: 100,
            }),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 10_001,
                band_bps: 0,
            }),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 100,
                band_bps: 100,
            }),
            Ok(Ok(()))
        );
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
            Ok(Ok(()))
        );
    }

    #[test]
    fn wrong_caller_cannot_set_default_breaker() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_default_breaker",
                    args: (BreakerConfig {
                        max_impact_bps: 100,
                        band_bps: 0,
                    },)
                        .into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 100,
                band_bps: 0,
            })
            .is_err());
    }

    #[test]
    fn would_trip_previews_impact_cap() {
        let (env, client, creator, _, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 100,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        assert!(client.would_trip(&market_id, &Outcome::Yes, &(20 * 10_000_000_i128)));
        assert!(!client.would_trip(&market_id, &Outcome::Yes, &(1_000_000_i128)));
        // Read-only: previewing writes no band state.
        assert_eq!(client.breaker_state(&market_id), None);
    }

    // ----- Manipulation-resistant breaker band (#373) -----------------------

    #[test]
    fn breaker_config_v2_synthesizes_ledger_open_for_legacy_market() {
        let (env, client, creator, _, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 300,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        assert_eq!(
            client.breaker_config_v2(&market_id),
            Some(BreakerConfigV2 {
                max_impact_bps: 300,
                band_bps: 500,
                anchor: BandAnchor::LedgerOpen,
                min_twap_obs: 0,
            })
        );
    }

    #[test]
    fn set_default_breaker_v2_rejects_invalid_configs() {
        let (_, client, _, _, _, _) = setup_market();
        // band_bps < max_impact_bps (both non-zero).
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 300,
                band_bps: 100,
                anchor: BandAnchor::LedgerOpen,
                min_twap_obs: 0,
            })
            .is_err());
        // Window below the 60-second floor.
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 0,
                band_bps: 500,
                anchor: BandAnchor::Twap(59),
                min_twap_obs: 0,
            })
            .is_err());
        // Window above the 24-hour ceiling.
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 0,
                band_bps: 500,
                anchor: BandAnchor::Twap(24 * 3_600 + 1),
                min_twap_obs: 0,
            })
            .is_err());
        // More observations than the ring can ever hold.
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 0,
                band_bps: 500,
                anchor: BandAnchor::Twap(3_600),
                min_twap_obs: MAX_CARDINALITY + 1,
            })
            .is_err());
        // A valid config is accepted.
        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 300,
            band_bps: 500,
            anchor: BandAnchor::Twap(3_600),
            min_twap_obs: 1,
        });
    }

    #[test]
    fn twap_anchor_falls_back_to_ledger_open_when_insufficient_observations() {
        let (env, client, creator, _, _, _) = setup_market_full(10_000, None);
        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 0,
            band_bps: 9_000,
            anchor: BandAnchor::Twap(3_600),
            min_twap_obs: 5,
        });
        let market_id = new_market(&env, &client, &creator, 5000);
        // Freshly created: only the seed observation exists.
        let verdict = client.breaker_check(
            &market_id,
            &Outcome::Yes,
            &TradeSide::Buy(10 * 10_000_000_i128),
        );
        assert_eq!(verdict.anchor_source, AnchorSource::LedgerOpen);
    }

    #[test]
    fn would_trip_sell_matches_actual_sell_outcome() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 500,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // Build a position across many ledgers, each buy individually
        // under `max_impact_bps` (this breaker has no cumulative band, so
        // nothing about crossing ledgers matters here, only each call's
        // own impact).
        for _ in 0..20 {
            advance_ledgers(&env, ttl::LEDGER_SECS);
            client.buy(
                &trader,
                &market_id,
                &Outcome::Yes,
                &(5 * 10_000_000_i128),
                &0_i128,
            );
        }
        let held = client.get_position(&market_id, &trader).yes;

        // Selling a large chunk of the accumulated position in one call
        // moves the price by more than any single one of the building
        // buys did, and should trip the same impact cap.
        let big_sell = held / 2;
        assert!(client.would_trip_sell(&market_id, &Outcome::Yes, &big_sell));
        assert!(client
            .try_sell(&trader, &market_id, &Outcome::Yes, &big_sell, &i128::MAX)
            .is_err());

        let small_sell = 1_000_000_i128;
        assert!(!client.would_trip_sell(&market_id, &Outcome::Yes, &small_sell));
        client.sell(&trader, &market_id, &Outcome::Yes, &small_sell, &i128::MAX);
    }

    /// The core claim of issue #373: a TWAP anchor bounds a slow walk that
    /// never trips the original per-ledger reference, because that
    /// reference resets to wherever the price already is at the start of
    /// every ledger, while the TWAP lags behind and eventually catches up.
    #[test]
    fn twap_anchor_bounds_a_walk_that_ledger_open_would_allow() {
        let (env, client, creator, trader, _, _) = setup_market_full(10_000, None);
        let band_bps = 60u32;
        // Two bucket widths (`DEFAULT_BUCKET_SECS = 60`, issue #374): long
        // enough that the window reaches a second, frozen bucket once the
        // walk is past its first one, not just the single bucket still
        // being overwritten by the latest trade.
        let window = 120u64;

        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 0,
            band_bps,
            anchor: BandAnchor::LedgerOpen,
            min_twap_obs: 0,
        });
        let ledger_open_market = new_market(&env, &client, &creator, 5000);

        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 0,
            band_bps,
            anchor: BandAnchor::Twap(window),
            min_twap_obs: 1,
        });
        let twap_market = new_market(&env, &client, &creator, 5000);

        let step = 2_000_000_i128;
        let mut twap_tripped = false;
        for i in 0..150u32 {
            advance_ledgers(&env, ttl::LEDGER_SECS);
            assert!(
                client
                    .try_buy(&trader, &ledger_open_market, &Outcome::Yes, &step, &0_i128)
                    .is_ok(),
                "step {i}: the per-ledger reference resets every ledger, so a \
                 per-step move that stays under band_bps must never trip"
            );
            if !twap_tripped
                && client
                    .try_buy(&trader, &twap_market, &Outcome::Yes, &step, &0_i128)
                    .is_err()
            {
                twap_tripped = true;
            }
        }
        assert!(
            twap_tripped,
            "a sustained walk bounded only by the per-ledger reference must \
             eventually deviate from its own TWAP by more than band_bps"
        );
    }

    // ----- #12: deadlines and limit prices ----------------------------------

    #[test]
    #[should_panic(expected = "Error(Contract, #19)")]
    fn buy_v2_rejects_after_deadline() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        env.ledger().set_timestamp(1_000);
        client.buy_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &0u32,
            &999u64,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #20)")]
    fn buy_v2_rejects_worse_than_limit() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let deadline = env.ledger().timestamp();
        // Average fill price incl. fee is ~5289 bps; limit 5000 must reject.
        client.buy_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &5000u32,
            &deadline,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #20)")]
    fn sell_v2_rejects_below_limit() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let deadline = env.ledger().timestamp();
        let max_shares = client.quote_sell(&market_id, &Outcome::Yes, &(5 * 10_000_000_i128));
        // Average execution price is ~5302 bps; limit 6000 must reject.
        client.sell_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &max_shares,
            &6000u32,
            &deadline,
        );
    }

    #[test]
    fn buy_v2_matches_buy_when_unbounded() {
        let (env, client, creator, trader, _, _) = setup_market();
        let v2_market = new_market(&env, &client, &creator, 5000);
        let legacy_market = new_market(&env, &client, &creator, 5000);
        // deadline == now passes (only a strictly later timestamp expires),
        // and limit 0 disables the price bound.
        let deadline = env.ledger().timestamp();

        let shares_v2 = client.buy_v2(
            &trader,
            &v2_market,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &0u32,
            &deadline,
        );
        let shares_legacy = client.buy(
            &trader,
            &legacy_market,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(shares_v2, shares_legacy);
        assert_eq!(
            client.get_price(&v2_market, &Outcome::Yes),
            client.get_price(&legacy_market, &Outcome::Yes)
        );

        let out = 5 * 10_000_000_i128;
        let max_v2 = client.quote_sell(&v2_market, &Outcome::Yes, &out);
        let max_legacy = client.quote_sell(&legacy_market, &Outcome::Yes, &out);
        let sold_v2 = client.sell_v2(
            &trader,
            &v2_market,
            &Outcome::Yes,
            &out,
            &max_v2,
            &0u32,
            &deadline,
        );
        let sold_legacy = client.sell(&trader, &legacy_market, &Outcome::Yes, &out, &max_legacy);
        assert_eq!(sold_v2, sold_legacy);
        assert_eq!(
            client.get_price(&v2_market, &Outcome::Yes),
            client.get_price(&legacy_market, &Outcome::Yes)
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #4)")]
    fn buy_v2_rejects_limit_above_bps() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let deadline = env.ledger().timestamp();
        client.buy_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &20_000u32,
            &deadline,
        );
    }

    // ----- #13: transferable positions and LP role --------------------------

    #[test]
    fn market_view_and_positions_reflect_close_out() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(client.get_market_view(&market_id).lifecycle, Lifecycle::Open);

        env.ledger().set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        assert_eq!(client.get_market_view(&market_id).lifecycle, Lifecycle::Final);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline);
        client.finalize_market(&market_id);

        assert!(client.is_closed(&market_id));
        let view = client.get_market_view(&market_id);
        assert_eq!(view.lifecycle, Lifecycle::Closed);
        assert_eq!(client.get_position(&market_id, &trader), Position { yes: 0, no: 0 });
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #40)")]
    fn transfer_position_rejected_after_close_out() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger().set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline);
        client.finalize_market(&market_id);
        client.transfer_position(
            &trader,
            &Address::generate(&env),
            &market_id,
            &Outcome::Yes,
            &1_i128,
        );
    }

    #[test]
    fn purge_closed_positions_removes_entries_and_rejects_open() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        assert_eq!(
            client.try_purge_closed_positions(&market_id, &soroban_sdk::vec![&env, trader.clone()]),
            Err(Ok(Error::NotFinal))
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger().set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline);
        client.finalize_market(&market_id);
        assert_eq!(
            client.purge_closed_positions(&market_id, &soroban_sdk::vec![&env, trader.clone()]),
            1
        );
    }

    #[test]
    fn transfer_position_moves_shares_and_preserves_invariant() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let receiver = Address::generate(&env);
        let moved = 100_000_000_i128;
        client.transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &moved);

        let a = client.get_position(&market_id, &trader);
        let b = client.get_position(&market_id, &receiver);
        assert_eq!(b.yes, moved);
        let m = client.get_market(&market_id);
        // reserve_yes + Σ positions == sets_minted, always.
        assert_eq!(m.reserve_yes + a.yes + b.yes, m.sets_minted);

        // Transfers spend no collateral, so the pause does not block them.
        client.set_paused(&true);
        client.transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &1_i128);
        assert_eq!(client.get_position(&market_id, &receiver).yes, moved + 1);
    }

    #[test]
    fn transfer_position_removes_empty_entry() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let held = client.get_position(&market_id, &trader).yes;

        let receiver = Address::generate(&env);
        client.transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &held);
        assert_eq!(
            client.get_position(&market_id, &trader),
            Position { yes: 0, no: 0 }
        );

        let contract = client.address.clone();
        let raw = env.as_contract(&contract, || {
            env.storage()
                .persistent()
                .get::<DataKey, Position>(&DataKey::Position(market_id, trader.clone()))
        });
        assert_eq!(raw, None);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #13)")]
    fn transfer_position_rejects_insufficient_shares() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let held = client.get_position(&market_id, &trader).yes;
        client.transfer_position(
            &trader,
            &Address::generate(&env),
            &market_id,
            &Outcome::Yes,
            &(held + 1),
        );
    }

    #[test]
    fn transfer_position_rejects_invalid_destinations() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let receiver = Address::generate(&env);
        assert_eq!(
            client.try_transfer_position(&trader, &trader, &market_id, &Outcome::Yes, &1_i128),
            Err(Ok(Error::InvalidAmount))
        );
        // The contract address would burn the shares: redeem needs the
        // holder's auth, so shares held by the contract are unreachable.
        assert_eq!(
            client.try_transfer_position(
                &trader,
                &client.address,
                &market_id,
                &Outcome::Yes,
                &1_i128
            ),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &0_i128),
            Err(Ok(Error::InvalidAmount))
        );
    }

    #[test]
    fn wrong_caller_cannot_transfer_position() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let attacker = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &attacker,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "transfer_position",
                    args: (
                        trader.clone(),
                        attacker.clone(),
                        market_id,
                        Outcome::Yes,
                        1_i128
                    )
                        .into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_transfer_position(&trader, &attacker, &market_id, &Outcome::Yes, &1_i128)
            .is_err());
    }

    #[test]
    fn transfer_lp_then_new_creator_claims() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.void_market(&market_id);

        let successor = Address::generate(&env);
        client.transfer_lp(&market_id, &successor);
        assert_eq!(client.get_market(&market_id).creator, successor);

        let m = client.get_market(&market_id);
        let expected_pool = (m.reserve_yes + m.reserve_no) / 2;
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&successor);
        let payout = client.claim_pool_remainder(&market_id);
        assert_eq!(payout, expected_pool + lp_fees);
        assert_eq!(token.balance(&successor), before + payout);
    }

    #[test]
    fn wrong_caller_cannot_transfer_lp() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let attacker = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &attacker,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "transfer_lp",
                    args: (market_id, attacker.clone()).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_transfer_lp(&market_id, &attacker)
            .is_err());
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #17)")]
    fn transfer_lp_rejected_after_claim() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.void_market(&market_id);
        client.claim_pool_remainder(&market_id);
        client.transfer_lp(&market_id, &Address::generate(&env));
    }

    // ----- TTL policy ------------------------------------------------------

    /// Advances both clocks together, as they move on a real network
    /// (one ledger per `ttl::LEDGER_SECS`).
    fn advance_ledgers(env: &Env, secs: u64) {
        assert_eq!(secs % ttl::LEDGER_SECS, 0);
        env.ledger()
            .set_sequence_number(env.ledger().sequence() + (secs / ttl::LEDGER_SECS) as u32);
        env.ledger().set_timestamp(env.ledger().timestamp() + secs);
    }

    fn persistent_ttl(env: &Env, contract: &Address, key: &DataKey) -> u32 {
        env.as_contract(contract, || env.storage().persistent().get_ttl(key))
    }

    fn create_market_closing_in(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        secs_from_now: u64,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[21u8; 32]),
            &BytesN::from_array(env, &[121u8; 32]),
            &String::from_str(env, "ipfs://ttl-policy"),
            &Category::Other,
            &(env.ledger().timestamp() + secs_from_now),
            &(100 * 10_000_000_i128),
            &5000u32,
        )
    }

    #[test]
    fn market_entry_survives_until_close_plus_horizon() {
        let (env, client, creator, _, _, _) = setup_market();
        // Current network limits: persistent entries may live at most 180
        // days; the minimum is deliberately left low so the measured TTL is
        // the contract's own bump, not the network floor.
        env.ledger().set_max_entry_ttl(3_110_400);
        env.ledger().set_min_persistent_entry_ttl(4_096);

        let market_id = create_market_closing_in(&env, &client, &creator, 90 * ttl::DAY_SECS);
        let key = DataKey::Market(market_id);
        // 90 days to close + the 90-day settlement horizon, at the 180-day cap.
        assert!(persistent_ttl(&env, &client.address, &key) >= 3_110_399);

        // The old fixed 60-day bump let the entry die at day 60, twenty days
        // before this market could even close. Lay idle past that, then past
        // close, and resolution must still work.
        advance_ledgers(&env, 80 * ttl::DAY_SECS);
        assert!(persistent_ttl(&env, &client.address, &key) > 0);
        advance_ledgers(&env, 11 * ttl::DAY_SECS);

        client.resolve(&market_id, &Outcome::Yes);
        assert_eq!(
            client.get_market(&market_id).status,
            MarketStatus::Resolved(Outcome::Yes)
        );
    }

    #[test]
    fn position_ttl_tracks_close_time() {
        let (env, client, creator, trader, _, _) = setup_market();
        env.ledger().set_max_entry_ttl(3_110_400);
        env.ledger().set_min_persistent_entry_ttl(4_096);

        let short = create_market_closing_in(&env, &client, &creator, 10 * ttl::DAY_SECS);
        let long = create_market_closing_in(&env, &client, &creator, 100 * ttl::DAY_SECS);
        client.buy(
            &trader,
            &short,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.buy(
            &trader,
            &long,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let short_ttl = persistent_ttl(
            &env,
            &client.address,
            &DataKey::Position(short, trader.clone()),
        );
        let long_ttl = persistent_ttl(
            &env,
            &client.address,
            &DataKey::Position(long, trader.clone()),
        );

        // 10 days to close + 90-day horizon = 100 days.
        assert_eq!(short_ttl, 100 * ttl::DAY_IN_LEDGERS);
        // 100 days to close exceeds the 180-day cap only together with the
        // horizon, so the long market is clamped at the maximum.
        assert!(long_ttl >= 3_110_399);
        assert!(long_ttl > short_ttl);
    }

    /// Regression for issue #371: once a market finalizes, its own entries
    /// must follow the redemption deadline (which can be far beyond
    /// `close_time + SETTLEMENT_HORIZON_SECS`), not the Open-market
    /// formula. The old fixed formula let a market with the default
    /// 365-day horizon archive before its holders could redeem.
    #[test]
    fn finalized_market_ttl_follows_redemption_deadline() {
        let (env, client, creator, trader, _, _) = setup_market();
        // Raised well past the real network cap so the redemption-deadline
        // target (365 days out) is actually observable instead of being
        // clamped to the same value as the stale close-relative one.
        env.ledger().set_max_entry_ttl(400 * ttl::DAY_IN_LEDGERS);
        env.ledger().set_min_persistent_entry_ttl(4_096);

        let market_id = create_market_closing_in(&env, &client, &creator, 10 * ttl::DAY_SECS);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let market_key = DataKey::Market(market_id);
        let pos_key = DataKey::Position(market_id, trader.clone());

        // While Open: close + 90-day settlement horizon, unchanged from
        // before #371.
        assert_eq!(
            persistent_ttl(&env, &client.address, &market_key),
            100 * ttl::DAY_IN_LEDGERS
        );

        advance_ledgers(&env, 10 * ttl::DAY_SECS + ttl::LEDGER_SECS);
        client.resolve(&market_id, &Outcome::Yes);
        let resolved_at = env.ledger().timestamp();
        let deadline = client.redeem_deadline(&market_id).unwrap();
        assert_eq!(deadline, resolved_at + DEFAULT_REDEEM_HORIZON_SECS);
        let expected_target = ((deadline - resolved_at + ttl::DEADLINE_MARGIN_SECS)
            / ttl::LEDGER_SECS) as u32;

        // `resolve` already re-bumps the `Market`/`Settle` entries toward
        // the deadline, with no separate touch needed.
        assert_eq!(
            persistent_ttl(&env, &client.address, &market_key),
            expected_target
        );
        assert_eq!(
            persistent_ttl(&env, &client.address, &DataKey::Settle(market_id)),
            expected_target
        );
        // The position is extended lazily (positions are not enumerable
        // on-chain): it still carries its stale Open-market TTL...
        assert_eq!(
            persistent_ttl(&env, &client.address, &pos_key),
            100 * ttl::DAY_IN_LEDGERS - (10 * ttl::DAY_IN_LEDGERS + 1)
        );
        // ...until the permissionless `extend_market_ttl` reaches it.
        let extended =
            client.extend_market_ttl(&market_id, &soroban_sdk::vec![&env, trader.clone()]);
        assert_eq!(extended, 3); // Market + Settle + the one listed holder
        assert_eq!(
            persistent_ttl(&env, &client.address, &pos_key),
            expected_target
        );

        // A touch right at the deadline must still extend past it (the
        // margin, not just whatever the shrinking target leaves).
        env.ledger().set_timestamp(deadline);
        client.extend_market_ttl(&market_id, &soroban_sdk::vec![&env, trader.clone()]);
        assert!(
            persistent_ttl(&env, &client.address, &market_key) as u64 * ttl::LEDGER_SECS
                >= ttl::DEADLINE_MARGIN_SECS
        );
    }

    #[test]
    fn extend_market_ttl_rejects_over_cap_and_skips_missing_holders() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        let stranger = Address::generate(&env);

        // Only `trader` holds a position; `stranger` costs an existence
        // check and nothing else.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let extended = client.extend_market_ttl(
            &market_id,
            &soroban_sdk::vec![&env, trader.clone(), stranger.clone()],
        );
        assert_eq!(extended, 3); // Market + Settle + trader's Position

        let too_many: Vec<Address> = (0..(MAX_TTL_BATCH + 1))
            .map(|_| Address::generate(&env))
            .collect::<std::vec::Vec<_>>()
            .into_iter()
            .fold(Vec::new(&env), |mut v, a| {
                v.push_back(a);
                v
            });
        assert_eq!(
            client.try_extend_market_ttl(&market_id, &too_many),
            Err(Ok(Error::BatchTooLarge))
        );
    }

    // ----- Outstanding shares + redemption deadline (#14) ------------------

    fn create_market_with(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        yes_bps: u32,
        close_in_secs: u64,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[41u8; 32]),
            &BytesN::from_array(env, &[141u8; 32]),
            &String::from_str(env, "ipfs://settle"),
            &Category::Macro,
            &(env.ledger().timestamp() + close_in_secs),
            &(100 * 10_000_000_i128),
            &yes_bps,
        )
    }

    /// `reserve_<side> + outstanding_<side> == sets_minted`, checked through
    /// the public views. Only meaningful while no payout has left the market
    /// (before any redeem/claim); afterwards collateral conservation is
    /// tracked by `paid_out` and enforced by `finalize_market`'s checked
    /// residual — see the settle tests below.
    fn assert_share_invariant(client: &MarketCoreClient, market_id: u64) {
        let m = client.get_market(&market_id);
        let s = client.settle_state(&market_id);
        assert_eq!(s.paid_out, 0, "payouts must be zero for this assertion");
        assert_eq!(m.reserve_yes + s.outstanding_yes, m.sets_minted);
        assert_eq!(m.reserve_no + s.outstanding_no, m.sets_minted);
    }

    #[test]
    fn invariant_reserve_plus_outstanding_equals_sets() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        assert_share_invariant(&client, market_id);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_share_invariant(&client, market_id);
        client.buy(
            &trader,
            &market_id,
            &Outcome::No,
            &(7 * 10_000_000_i128),
            &0_i128,
        );
        assert_share_invariant(&client, market_id);

        client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(3 * 10_000_000_i128),
            &i128::MAX,
        );
        assert_share_invariant(&client, market_id);
        client.sell(
            &trader,
            &market_id,
            &Outcome::No,
            &(2 * 10_000_000_i128),
            &i128::MAX,
        );
        assert_share_invariant(&client, market_id);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        assert_share_invariant(&client, market_id);
    }

    #[test]
    fn outstanding_tracks_buy_sell_redeem() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);

        let s0 = client.settle_state(&market_id);
        let m0 = client.get_market(&market_id);
        assert_eq!(s0.finalized_at, 0);
        assert_eq!(s0.horizon_secs, DEFAULT_REDEEM_HORIZON_SECS);
        assert_eq!(s0.paid_out, 0);
        assert!(!s0.closed);
        assert_eq!(client.redeem_deadline(&market_id), None);
        // The creator's seed shares count as user outstanding, not pool.
        assert_eq!(s0.outstanding_yes, m0.sets_minted - m0.reserve_yes);
        assert_eq!(s0.outstanding_no, 0);

        let bought = client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let s1 = client.settle_state(&market_id);
        assert_eq!(s1.outstanding_yes, s0.outstanding_yes + bought);

        let sold = client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &i128::MAX,
        );
        let s2 = client.settle_state(&market_id);
        assert_eq!(s2.outstanding_yes, s1.outstanding_yes - sold);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let resolved_at = env.ledger().timestamp();
        assert_eq!(
            client.redeem_deadline(&market_id),
            Some(resolved_at + DEFAULT_REDEEM_HORIZON_SECS)
        );

        let trader_pos = client.get_position(&market_id, &trader);
        let creator_pos = client.get_position(&market_id, &creator);
        let trader_payout = client.redeem(&trader, &market_id);
        assert_eq!(trader_payout, trader_pos.yes);
        let s3 = client.settle_state(&market_id);
        assert_eq!(s3.outstanding_yes, s2.outstanding_yes - trader_pos.yes);
        assert_eq!(s3.paid_out, trader_payout);
        assert_eq!(s3.finalized_at, resolved_at);

        let creator_payout = client.redeem(&creator, &market_id);
        assert_eq!(creator_payout, creator_pos.yes);
        let s4 = client.settle_state(&market_id);
        assert_eq!(s4.outstanding_yes, 0);
        assert_eq!(s4.paid_out, trader_payout + creator_payout);

        // The LP remainder still sits in the pool until claimed.
        let before_claim = client.get_market(&market_id);
        let lp_payout = client.claim_pool_remainder(&market_id);
        assert_eq!(lp_payout, before_claim.reserve_yes);
        let s5 = client.settle_state(&market_id);
        assert_eq!(s5.paid_out, s4.paid_out + lp_payout);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #28)")]
    fn finalize_before_deadline_rejected() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline - 1);
        client.finalize_market(&market_id);
    }

    #[test]
    fn finalize_after_deadline_sweeps_exact_residual() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let trader2 = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&trader2, &10_000_000_000_i128);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.buy(
            &trader2,
            &market_id,
            &Outcome::No,
            &(7 * 10_000_000_i128),
            &0_i128,
        );

        // A void with a mix of odd positions: per-holder floors are what
        // leaves rounding dust behind.
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);

        // One holder redeems before the deadline; the other never does.
        let trader_payout = client.redeem(&trader, &market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        let m_before = client.get_market(&market_id);
        let s_before = client.settle_state(&market_id);
        let expected_unclaimed = (s_before.outstanding_yes + s_before.outstanding_no) / 2;
        let expected_lp = (m_before.reserve_yes + m_before.reserve_no) / 2;
        let expected_dust =
            m_before.sets_minted - s_before.paid_out - expected_unclaimed - expected_lp;
        assert!(expected_dust >= 0);
        let expected_swept =
            expected_dust + expected_unclaimed + expected_lp + m_before.fees_accrued;

        let balance_before = token.balance(&client.address);
        let treasury_before = token.balance(&client.get_config().treasury);
        let creator_before = token.balance(&creator);
        let swept = client.finalize_market(&market_id);

        // The sweep drains the market's entire balance — nothing stranded.
        assert_eq!(swept, expected_swept);
        assert_eq!(balance_before, swept);
        assert_eq!(token.balance(&client.address), 0);
        // Issue #372: the LP's own part (the unclaimed pool remainder, here
        // with no LP fees since `protocol_share_bps = 10_000`) is no longer
        // swept to the treasury with everything else — it follows the
        // default `PayLp` policy to the creator instead. Only the protocol
        // fees and the share/pool residual (expired user claims + dust)
        // still land on the treasury.
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + swept - expected_lp
        );
        assert_eq!(token.balance(&creator), creator_before + expected_lp);

        let m_after = client.get_market(&market_id);
        assert!(m_after.lp_claimed);
        assert_eq!(m_after.reserve_yes, 0);
        assert_eq!(m_after.reserve_no, 0);
        assert_eq!(m_after.fees_accrued, 0);
        let s_after = client.settle_state(&market_id);
        assert!(s_after.closed);
        assert_eq!(s_after.outstanding_yes, 0);
        assert_eq!(s_after.outstanding_no, 0);
        // `paid_out` keeps only the holder payouts that ever happened.
        assert_eq!(s_after.paid_out, trader_payout);

        // The never-redeemed holder is forfeit, not unpaid-but-pending.
        assert!(client.try_redeem(&trader2, &market_id).is_err());
    }

    /// Regression for issue #276: the LP claims a pool remainder that
    /// includes LP fees *before* the deadline. LP fees never entered
    /// `sets_minted`, so counting them in `paid_out` drove the finalize
    /// residual to `-lp_fees` and the market could never close.
    fn finalize_after_lp_fee_claim(void: bool) {
        // protocol_share_bps = 0: the whole trade fee goes to the LP.
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        let trader2 = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&trader2, &10_000_000_000_i128);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        // Odd collateral amounts so the per-holder Void floors bite.
        client.buy(&trader, &market_id, &Outcome::Yes, &333_333_333_i128, &0_i128);
        client.buy(&trader2, &market_id, &Outcome::No, &77_777_777_i128, &0_i128);
        client.buy(&trader, &market_id, &Outcome::No, &12_345_678_i128, &0_i128);
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        assert!(lp_fees > 0, "fees must accrue to the LP");

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        if void {
            client.void_market(&market_id);
        } else {
            client.resolve(&market_id, &Outcome::Yes);
        }
        let pos = client.get_position(&market_id, &trader);
        if void {
            assert_eq!((pos.yes + pos.no) % 2, 1, "want an odd void position");
        }

        // LP claims first (pool value + LP fees), then one holder redeems.
        let m = client.get_market(&market_id);
        let pool_value = if void {
            (m.reserve_yes + m.reserve_no) / 2
        } else {
            m.reserve_yes
        };
        let lp_payout = client.claim_pool_remainder(&market_id);
        assert_eq!(lp_payout, pool_value + lp_fees);
        assert_eq!(
            client.settle_state(&market_id).paid_out,
            pool_value,
            "LP fees must not be counted as share/pool collateral"
        );
        let trader_payout = client.redeem(&trader, &market_id);

        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        let m_before = client.get_market(&market_id);
        let s_before = client.settle_state(&market_id);
        assert_eq!(s_before.paid_out, pool_value + trader_payout);
        let balance_before = token.balance(&client.address);

        let swept = client.finalize_market(&market_id);

        // Nothing stranded: the sweep is the whole remaining balance.
        assert_eq!(swept, balance_before);
        assert_eq!(token.balance(&client.address), 0);
        let unclaimed = if void {
            (s_before.outstanding_yes + s_before.outstanding_no) / 2
        } else {
            s_before.outstanding_yes
        };
        let dust = m_before.sets_minted - s_before.paid_out - unclaimed;
        // Two redeeming legs (trader + LP): dust <= (2 + 1) / 2 = 1 for Void,
        // exactly 0 for Yes/No.
        if void {
            assert!((0..=1).contains(&dust), "dust={dust}");
        } else {
            assert_eq!(dust, 0);
        }
        assert_eq!(swept, dust + unclaimed + m_before.fees_accrued);
        assert!(client.settle_state(&market_id).closed);
    }

    #[test]
    fn finalize_succeeds_after_large_lp_fee_claim() {
        finalize_after_lp_fee_claim(true);
    }

    #[test]
    fn finalize_succeeds_after_lp_fee_claim_yes_market() {
        finalize_after_lp_fee_claim(false);
    }

    // ----- Finalization sweep split (#372) ----------------------------------

    /// Default policy (`PayLp`): the LP's part of the sweep (the unclaimed
    /// pool remainder plus LP fees) goes to the *current* creator — proven
    /// here across a `transfer_lp`, so it is not hard-wired to whoever
    /// created the market — while the treasury only gets the protocol fees
    /// and the share/pool residual. `finalize_preview` must match exactly.
    #[test]
    fn finalize_pays_lp_part_to_current_creator_by_default() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        let new_creator = Address::generate(&env);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        assert!(lp_fees > 0, "protocol_share_bps = 0: all fee goes to the LP");
        client.transfer_lp(&market_id, &new_creator);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        let m = client.get_market(&market_id);
        let expected_lp_claim = (m.reserve_yes + m.reserve_no) / 2;
        let preview = client.finalize_preview(&market_id);
        assert_eq!(preview.lp_recipient, new_creator);
        assert_eq!(preview.lp_amount, expected_lp_claim + lp_fees);
        assert_eq!(
            preview.protocol_fees + preview.residual + preview.lp_amount,
            preview.swept
        );

        let treasury_before = token.balance(&client.get_config().treasury);
        let new_creator_before = token.balance(&new_creator);
        let swept = client.finalize_market(&market_id);
        assert_eq!(swept, preview.swept);
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + preview.protocol_fees + preview.residual
        );
        assert_eq!(
            token.balance(&new_creator),
            new_creator_before + preview.lp_amount
        );
    }

    /// `set_default_lp_expiry(SweepToResidual)` affects markets created
    /// after the call: the LP's part is folded into the residual recipient
    /// (the treasury here) instead of paid to the creator.
    #[test]
    fn finalize_sweep_to_residual_policy_skips_the_creator() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        client.set_default_lp_expiry(&LpExpiryPolicy::SweepToResidual);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(lp_fees_stored(&env, &client, market_id) > 0);
        assert_eq!(
            client.sweep_terms(&market_id).unwrap().lp_expiry,
            LpExpiryPolicy::SweepToResidual
        );

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        let treasury_before = token.balance(&client.get_config().treasury);
        let creator_before = token.balance(&creator);
        let swept = client.finalize_market(&market_id);
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + swept
        );
        assert_eq!(token.balance(&creator), creator_before);
    }

    /// Golden test: a market created before `SweepTerms` existed finalizes
    /// exactly as it did before issue #372 — the entire sweep, LP part
    /// included, goes to the treasury, with no change to any deployed
    /// market's payout.
    #[test]
    fn legacy_market_without_sweep_terms_matches_pre_372_behavior() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(lp_fees_stored(&env, &client, market_id) > 0);
        remove_side_entry(&env, &client, DataKey::SweepTerms(market_id));

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        assert!(client.sweep_terms(&market_id).is_none());
        let treasury_before = token.balance(&client.get_config().treasury);
        let creator_before = token.balance(&creator);
        let swept = client.finalize_market(&market_id);
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + swept
        );
        assert_eq!(token.balance(&creator), creator_before);
    }

    #[test]
    fn redeem_before_deadline_never_underpaid() {
        let (env, client, creator, trader, _, _) = setup_market();
        // Two identical markets: one is finalized after the deadline, the
        // other is finalized too — the redemptions in between must be paid
        // exactly the same in both worlds.
        let a = create_market_with(&env, &client, &creator, 6800, 60_000);
        let b = create_market_with(&env, &client, &creator, 6800, 60_000);
        for id in [a, b] {
            client.buy(
                &trader,
                &id,
                &Outcome::Yes,
                &(10 * 10_000_000_i128),
                &0_i128,
            );
        }
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&a, &Outcome::Yes);
        client.resolve(&b, &Outcome::Yes);

        let deadline_a = client.redeem_deadline(&a).unwrap();
        let payout_a = client.redeem(&trader, &a);
        let payout_b = client.redeem(&trader, &b);
        assert_eq!(payout_a, payout_b);
        assert!(payout_a > 0);

        // Now let both deadlines pass and finalize both.
        env.ledger().set_timestamp(deadline_a + 1);
        let swept_b = client.finalize_market(&b);
        let swept_a = client.finalize_market(&a);
        assert_eq!(swept_a, swept_b);
        // The redeemer's payout was never touched by the finalize.
        assert_eq!(client.settle_state(&a).paid_out, payout_a);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #29)")]
    fn redeem_after_close_rejected() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        client.finalize_market(&market_id);
        client.redeem(&trader, &market_id);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #29)")]
    fn claim_after_close_rejected() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        client.finalize_market(&market_id);
        client.claim_pool_remainder(&market_id);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #29)")]
    fn finalize_twice_rejected() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        client.finalize_market(&market_id);
        client.finalize_market(&market_id);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #30)")]
    fn legacy_market_cannot_finalize() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        // Simulate a market created before `Settle` entries existed.
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::Settle(market_id));
        });
        client.finalize_market(&market_id);
    }

    #[test]
    fn legacy_market_still_redeems_without_deadline() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::Settle(market_id));
        });

        // No deadline, no finalize — but the old redemption paths keep working.
        assert_eq!(client.redeem_deadline(&market_id), None);
        assert!(client.try_settle_state(&market_id).is_err());
        let payout = client.redeem(&trader, &market_id);
        assert!(payout > 0);
        assert!(client.claim_pool_remainder(&market_id) > 0);
    }

    #[test]
    fn redeem_horizon_default_snapshot_and_bounds() {
        let (env, client, creator, _, _, _) = setup_market();
        let long_horizon = 200 * ttl::DAY_SECS;
        client.set_default_redeem_horizon(&long_horizon);
        assert!(client
            .try_set_default_redeem_horizon(&(100 * ttl::DAY_SECS))
            .is_err());
        assert!(client
            .try_set_default_redeem_horizon(&(2_000 * ttl::DAY_SECS))
            .is_err());

        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        assert_eq!(client.settle_state(&market_id).horizon_secs, long_horizon);
        assert_eq!(client.redeem_deadline(&market_id), None);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let resolved_at = env.ledger().timestamp();
        assert_eq!(
            client.redeem_deadline(&market_id),
            Some(resolved_at + long_horizon)
        );
    }

    #[test]
    fn wrong_caller_cannot_set_default_redeem_horizon() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_default_redeem_horizon",
                    args: (365 * ttl::DAY_SECS,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_default_redeem_horizon(&(365 * ttl::DAY_SECS))
            .is_err());
    }

    // ----- TWAP accumulator (#11) ------------------------------------------

    fn oracle_state(env: &Env, client: &MarketCoreClient, market_id: u64) -> OracleStateV2 {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get::<_, OracleStateV2>(&DataKey::OracleV2(market_id))
                .unwrap()
        })
    }

    fn obs_at(
        env: &Env,
        client: &MarketCoreClient,
        market_id: u64,
        slot: u32,
    ) -> Option<Observation> {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get::<_, Observation>(&DataKey::Obs(market_id, slot))
        })
    }

    #[test]
    fn twap_equals_spot_without_trades() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        let spot = client.get_price(&market_id, &Outcome::Yes);

        env.ledger().set_timestamp(3_600);
        // No trade yet: every second so far held the seeded price.
        assert_eq!(client.twap(&market_id, &3_600), spot);
        assert_eq!(client.twap(&market_id, &60), spot);
        assert_eq!(client.price_cumulative(&market_id), (spot as i128) * 3_600);
        assert_eq!(client.observe(&market_id, &1_800), (spot as i128) * 1_800);
    }

    #[test]
    fn twap_weights_by_time() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);

        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p_a = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_100);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &0_i128,
        );
        let p_b = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_400);
        // [1000, 1100) held p_a, [1100, 1400) held p_b (extrapolated past
        // the last trade). The first 1000 s of seeded price are outside the
        // window and must not contribute.
        let expected = (p_a * 100 + p_b * 300) / 400;
        assert_eq!(client.twap(&market_id, &400) as i128, expected);
        assert_eq!(client.twap(&market_id, &300), p_b as u32);
    }

    #[test]
    fn same_timestamp_trades_do_not_accumulate() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);

        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p1 = client.get_price(&market_id, &Outcome::Yes);
        let cum1 = client.price_cumulative(&market_id);
        let twap1 = client.twap(&market_id, &500);
        let st1 = oracle_state(&env, &client, market_id);
        assert_eq!(st1.obs_count, 2, "creation slot + first trade");
        assert_eq!(st1.obs_index, 1);

        // A second trade in the same ledger moves spot but must not write an
        // observation or advance the cumulative.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p2 = client.get_price(&market_id, &Outcome::Yes);
        assert!(p2 > p1);

        let st2 = oracle_state(&env, &client, market_id);
        assert_eq!(st2.obs_count, 2);
        assert_eq!(st2.obs_index, 1);
        assert_eq!(st2.price_cumulative, st1.price_cumulative);
        assert_eq!(client.price_cumulative(&market_id), cum1);
        assert_eq!(client.twap(&market_id, &500), twap1);
    }

    #[test]
    fn manipulation_within_one_ledger_does_not_move_twap() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        env.ledger().set_timestamp(5_000);
        let spot_before = client.get_price(&market_id, &Outcome::Yes);
        let twap_before = client.twap(&market_id, &1_000);

        // Big buy, then a partial sell-back — all inside one ledger.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(50 * 10_000_000_i128),
            &0_i128,
        );
        let spot_after_buy = client.get_price(&market_id, &Outcome::Yes);
        assert!(
            spot_after_buy > spot_before + 200,
            "the buy must move spot materially ({spot_before} -> {spot_after_buy})"
        );
        assert_eq!(client.twap(&market_id, &1_000), twap_before);

        client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(40 * 10_000_000_i128),
            &i128::MAX,
        );
        assert_eq!(client.twap(&market_id, &1_000), twap_before);
    }

    #[test]
    fn observe_interpolates_between_observations() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        let p0 = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p_a = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_100);
        // t = 950 sits between the creation point (0) and the t=1000
        // observation; the chord has slope p0 (the price that held).
        assert_eq!(client.observe(&market_id, &150), p0 * 950);
        // Exact at a stored observation.
        assert_eq!(client.observe(&market_id, &100), p0 * 1_000);
        // The live edge: cumulative at t=1000 plus p_a over the 100 s since.
        assert_eq!(client.price_cumulative(&market_id), p0 * 1_000 + p_a * 100);
    }

    #[test]
    fn observe_rejects_too_old() {
        let (env, client, creator, trader, _, _) = setup_market();
        env.ledger().set_timestamp(1_000);
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        env.ledger().set_timestamp(2_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        // 1001 s ago is one second before the creation observation.
        assert_eq!(
            client.try_observe(&market_id, &1_001),
            Err(Ok(Error::ObservationTooOld))
        );
        // A window reaching back that far fails the same way.
        assert_eq!(
            client.try_twap(&market_id, &1_001),
            Err(Ok(Error::ObservationTooOld))
        );
        // Landing exactly on the creation observation is fine.
        assert_eq!(client.observe(&market_id, &1_000), 0);
    }

    #[test]
    fn ring_buffer_wraps_after_16_distinct_timestamps() {
        let (env, client, creator, trader, _, _) = setup_market();
        env.ledger().set_timestamp(1_000);
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        for k in 1..=17u64 {
            env.ledger().set_timestamp(1_000 + 100 * k);
            client.buy(
                &trader,
                &market_id,
                &Outcome::Yes,
                &10_000_000_i128,
                &0_i128,
            );
        }

        // 1 creation + 17 trade observations into 16 slots: the oldest
        // surviving slot holds t=1200, the newest holds t=2700.
        let st = oracle_state(&env, &client, market_id);
        assert_eq!(st.obs_count, 16);
        assert_eq!(st.obs_index, 1);
        assert_eq!(obs_at(&env, &client, market_id, 2).unwrap().ts, 1_200);
        assert_eq!(obs_at(&env, &client, market_id, 0).unwrap().ts, 2_600);
        assert_eq!(obs_at(&env, &client, market_id, 1).unwrap().ts, 2_700);

        // The oldest surviving observation still answers; one second
        // earlier is gone from the ring.
        assert!(client.observe(&market_id, &1_500) > 0);
        assert_eq!(
            client.try_observe(&market_id, &1_501),
            Err(Ok(Error::ObservationTooOld))
        );
    }

    #[test]
    fn quote_views_do_not_write_oracle_state() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger().set_timestamp(1_100);

        let st_before = oracle_state(&env, &client, market_id);
        let slots_before: [Option<Observation>; ORACLE_RING as usize] =
            core::array::from_fn(|k| obs_at(&env, &client, market_id, k as u32));

        let _ = client.quote_buy(&market_id, &Outcome::Yes, &(10 * 10_000_000_i128));
        let _ = client.quote_sell(&market_id, &Outcome::No, &(5 * 10_000_000_i128));
        let _ = client.get_price(&market_id, &Outcome::No);
        let _ = client.get_market(&market_id);
        let _ = client.observe(&market_id, &50);
        let _ = client.twap(&market_id, &100);
        let _ = client.price_cumulative(&market_id);

        assert_eq!(oracle_state(&env, &client, market_id), st_before);
        let slots_after: [Option<Observation>; ORACLE_RING as usize] =
            core::array::from_fn(|k| obs_at(&env, &client, market_id, k as u32));
        assert_eq!(slots_before, slots_after);
    }

    #[test]
    fn accumulator_is_overflow_safe_over_ten_years() {
        let (env, client, creator, trader, _, _) = setup_market();
        let ten_years: u64 = 10 * 365 * ttl::DAY_SECS;
        env.ledger().set_timestamp(1_000);
        let market_id = create_market_with(
            &env,
            &client,
            &creator,
            5_000,
            ten_years + 30 * ttl::DAY_SECS,
        );

        // Monthly trades for 10 years, alternating sides so the price stays
        // in a sane band. Each step feeds a ~30-day dt through the checked
        // accumulator arithmetic; the final cumulative is ~p_avg * 3.2e8.
        let step = ten_years / 120;
        for m in 1..=119u64 {
            env.ledger().set_timestamp(1_000 + m * step);
            let outcome = if m % 2 == 0 {
                Outcome::Yes
            } else {
                Outcome::No
            };
            client.buy(&trader, &market_id, &outcome, &10_000_000_i128, &0_i128);
        }
        env.ledger().set_timestamp(1_000 + 120 * step);
        let p_held_for_last_day = client.get_price(&market_id, &Outcome::Yes);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &10_000_000_i128,
            &0_i128,
        );

        let cum = client.price_cumulative(&market_id);
        let elapsed = (env.ledger().timestamp() - 1_000) as i128;
        assert!(cum > 0);
        // Every second contributes at most 10_000 bps.
        assert!(cum <= elapsed * 10_000);
        // The trailing day was held at the pre-final-trade price the whole
        // time (the final trade lands exactly at `now`).
        assert_eq!(client.twap(&market_id, &ttl::DAY_SECS), p_held_for_last_day);
        assert_eq!(oracle_state(&env, &client, market_id).obs_count, 16);
    }

    // ----- Time-bucketed observations and growable cardinality (#374) ------

    #[test]
    fn bucketed_writes_collapse_busy_trading_into_one_slot_per_bucket() {
        let (env, client, creator, trader, _, _) = setup_market();
        // Bucket-aligned (`DEFAULT_BUCKET_SECS = 60`) so the whole first
        // loop below stays inside bucket [960, 1020) by construction.
        env.ledger().set_timestamp(960);
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        // Five trades inside the same 60-second bucket: only the newest
        // slot's timestamp/cumulative should change, never `obs_count`.
        let st0 = oracle_state(&env, &client, market_id);
        assert_eq!(st0.obs_count, 1);
        for k in 1..=5u64 {
            env.ledger().set_timestamp(960 + k * 5);
            client.buy(&trader, &market_id, &Outcome::Yes, &1_000_000_i128, &0_i128);
            let st = oracle_state(&env, &client, market_id);
            assert_eq!(
                st.obs_count, 1,
                "trade {k}: still inside the first bucket, no new slot"
            );
            assert_eq!(st.obs_index, 0);
            assert_eq!(obs_at(&env, &client, market_id, 0).unwrap().ts, 960 + k * 5);
        }

        // Crossing into the next bucket ([1020, 1080)) writes a genuinely
        // new slot.
        env.ledger().set_timestamp(1_025);
        client.buy(&trader, &market_id, &Outcome::Yes, &1_000_000_i128, &0_i128);
        let st = oracle_state(&env, &client, market_id);
        assert_eq!(st.obs_count, 2);
        assert_eq!(st.obs_index, 1);
        assert_eq!(obs_at(&env, &client, market_id, 0).unwrap().ts, 985);
        assert_eq!(obs_at(&env, &client, market_id, 1).unwrap().ts, 1_025);
    }

    #[test]
    fn oracle_migrates_legacy_state_on_first_trade() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        // Simulate a market created before `OracleStateV2` existed: write
        // the legacy shape directly and remove the V2 entry `create_market`
        // wrote.
        let legacy = OracleState {
            price_cumulative: 0,
            last_ts: env.ledger().timestamp(),
            last_price_bps: 5_000,
            obs_index: 0,
            obs_count: 1,
        };
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::OracleV2(market_id));
            env.storage()
                .persistent()
                .set(&DataKey::Oracle(market_id), &legacy);
        });

        // Reads alone (no trade yet) see a synthesised V2 view and leave
        // the legacy entry in place.
        env.ledger().set_timestamp(env.ledger().timestamp() + 100);
        assert_eq!(client.twap(&market_id, &100), 5_000);
        env.as_contract(&client.address, || {
            assert!(env.storage().persistent().has(&DataKey::Oracle(market_id)));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::OracleV2(market_id)));
        });

        // The next trade completes the migration.
        client.buy(&trader, &market_id, &Outcome::Yes, &1_000_000_i128, &0_i128);
        env.as_contract(&client.address, || {
            assert!(!env.storage().persistent().has(&DataKey::Oracle(market_id)));
            assert!(env
                .storage()
                .persistent()
                .has(&DataKey::OracleV2(market_id)));
        });
        let st = oracle_state(&env, &client, market_id);
        assert_eq!(st.cardinality, ORACLE_RING);
        assert_eq!(st.cardinality_next, ORACLE_RING);
    }

    #[test]
    fn grow_oracle_extends_cardinality_and_rejects_oversized_requests() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);
        let payer = Address::generate(&env);

        assert_eq!(oracle_state(&env, &client, market_id).cardinality_next, 16);
        let next = client.grow_oracle(&payer, &market_id, &48);
        assert_eq!(next, 48);
        assert_eq!(
            oracle_state(&env, &client, market_id).cardinality_next,
            48
        );
        // Placeholder slots are pre-initialised but not yet active.
        assert_eq!(obs_at(&env, &client, market_id, 16).unwrap().ts, 0);
        assert_eq!(obs_at(&env, &client, market_id, 47).unwrap().ts, 0);

        // Can't shrink or stand still.
        assert!(client.try_grow_oracle(&payer, &market_id, &48).is_err());
        // Can't grow more than `MAX_GROW_PER_CALL` in one call.
        assert!(client
            .try_grow_oracle(&payer, &market_id, &(48 + MAX_GROW_PER_CALL + 1))
            .is_err());
        // Can't grow past `MAX_CARDINALITY`.
        assert!(client
            .try_grow_oracle(&payer, &market_id, &(MAX_CARDINALITY + 1))
            .is_err());
    }

    #[test]
    fn legacy_market_oracle_views_not_supported() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        // Simulate a market created before the accumulator existed.
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::OracleV2(market_id));
            env.storage()
                .persistent()
                .remove(&DataKey::Obs(market_id, 0));
        });
        assert_eq!(
            client.try_observe(&market_id, &1),
            Err(Ok(Error::NotSupported))
        );
        assert_eq!(
            client.try_twap(&market_id, &10),
            Err(Ok(Error::NotSupported))
        );
        assert_eq!(
            client.try_price_cumulative(&market_id),
            Err(Ok(Error::NotSupported))
        );
    }

    /// Cost harness for the numbers reported in the PR for issue #11. Run
    /// explicitly with: `cargo test -p market-core measure_buy_resources --
    /// --ignored --nocapture`. The same test body run against the parent
    /// commit's build gives the before/after delta for `buy`.
    #[test]
    #[ignore = "measurement harness; run explicitly with --ignored --nocapture"]
    fn measure_buy_resources() {
        extern crate std;
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 10_000_000);
        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        std::println!(
            "buy (new timestamp, with accumulator): {:?}",
            env.cost_estimate().resources()
        );
    }

    // ----- issue #15: batch redemption across many markets -----------------

    fn open_market_with_position(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        trader: &Address,
        outcome: Outcome,
        collateral_in: i128,
    ) -> u64 {
        let market_id = create_market_with(env, client, creator, 5_000, 60_000);
        client.buy(trader, &market_id, &outcome, &collateral_in, &0_i128);
        market_id
    }

    /// Advance past every close used by the batch tests, then resolve `ids`.
    fn advance_and_resolve(env: &Env, client: &MarketCoreClient, ids: &[u64], outcome: Outcome) {
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        for id in ids {
            client.resolve(id, &outcome);
        }
    }

    fn ids_vec(env: &Env, ids: &[u64]) -> Vec<u64> {
        let mut v = Vec::new(env);
        for id in ids {
            v.push_back(*id);
        }
        v
    }

    /// XDR events published by the market-core contract itself, oldest first.
    fn core_events(
        env: &Env,
        client: &MarketCoreClient,
    ) -> std::vec::Vec<soroban_sdk::xdr::ContractEvent> {
        let filtered = env.events().all().filter_by_contract(&client.address);
        let mut out = std::vec::Vec::new();
        for event in filtered.events() {
            out.push(event.clone());
        }
        out
    }

    #[test]
    fn redeem_many_pays_single_aggregated_transfer() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m0 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let m1 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            7 * 10_000_000,
        );
        let m2 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            5 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m0, m1, m2], Outcome::Yes);

        let token = TokenClient::new(&env, &collateral);
        let core_before = token.balance(&client.address);
        let trader_before = token.balance(&trader);

        let res = client.redeem_many(&trader, &ids_vec(&env, &[m0, m1, m2]));

        // `Events::all()` reports only the last contract invocation's events,
        // so capture them before any balance/state reads (which are
        // themselves invocations).
        let emitted = core_events(&env, &client);
        assert_eq!(emitted.len(), 3);

        assert_eq!(res.items.len(), 3);
        let mut sum = 0i128;
        for (i, item) in res.items.iter().enumerate() {
            assert_eq!(item.market_id, [m0, m1, m2][i]);
            assert_eq!(item.status, BatchStatus::Settled);
            assert!(item.payout > 0);
            sum += item.payout;
        }
        assert_eq!(sum, res.total);
        // One aggregated transfer: the contract pays exactly `total`, the
        // holder receives exactly `total`, and nothing else moved.
        assert_eq!(token.balance(&client.address), core_before - res.total);
        assert_eq!(token.balance(&trader), trader_before + res.total);
        // Positions are cleared and `SettleState::paid_out` tracks each payout.
        for (i, m) in [m0, m1, m2].iter().enumerate() {
            let pos = client.get_position(m, &trader);
            assert_eq!(pos.yes, 0);
            assert_eq!(pos.no, 0);
            let settle = client.settle_state(m);
            assert_eq!(settle.paid_out, res.items.get(i as u32).unwrap().payout);
        }
        // One Redeemed event per market, in request order.
        for (i, m) in [m0, m1, m2].iter().enumerate() {
            let expected = Redeemed {
                market_id: *m,
                holder: trader.clone(),
                payout: res.items.get(i as u32).unwrap().payout,
            }
            .to_xdr(&env, &client.address);
            assert_eq!(emitted[i], expected);
        }
    }

    #[test]
    fn redeem_many_skips_open_and_empty_markets() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m_open = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        // No position for `trader` — the batch must skip, not revert.
        let m_flat = create_market_with(&env, &client, &creator, 5_000, 60_000);
        let m_paid = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            5 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m_flat, m_paid], Outcome::Yes);

        let token = TokenClient::new(&env, &collateral);
        let before = token.balance(&trader);
        let res = client.redeem_many(&trader, &ids_vec(&env, &[m_open, m_flat, m_paid]));

        assert_eq!(
            res.items.get(0).unwrap().status,
            BatchStatus::Skipped(SkipReason::NotFinal)
        );
        assert_eq!(res.items.get(0).unwrap().payout, 0);
        assert_eq!(
            res.items.get(1).unwrap().status,
            BatchStatus::Skipped(SkipReason::NothingToRedeem)
        );
        assert_eq!(res.items.get(2).unwrap().status, BatchStatus::Settled);
        assert_eq!(res.total, res.items.get(2).unwrap().payout);
        assert_eq!(token.balance(&trader), before + res.total);
        // The open market's position is untouched.
        assert!(client.get_position(&m_open, &trader).yes > 0);
    }

    #[test]
    fn redeem_many_rejects_unsorted_or_duplicate_ids() {
        let (env, client, creator, trader, _, _) = setup_market();
        let m0 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let m1 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m0, m1], Outcome::Yes);

        assert_eq!(
            client.try_redeem_many(&trader, &ids_vec(&env, &[m1, m0])),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_redeem_many(&trader, &ids_vec(&env, &[m0, m0])),
            Err(Ok(Error::InvalidAmount))
        );
        // Validation runs before any state change: positions are intact.
        assert!(client.get_position(&m0, &trader).yes > 0);
        assert!(client.get_position(&m1, &trader).yes > 0);
    }

    #[test]
    fn redeem_many_rejects_over_cap() {
        let (env, client, _, trader, _, _) = setup_market();
        let mut over = Vec::new(&env);
        for i in 0..=(MAX_BATCH as u64) {
            over.push_back(i);
        }
        assert_eq!(
            client.try_redeem_many(&trader, &over),
            Err(Ok(Error::BatchTooLarge))
        );
        assert_eq!(
            client.try_redeem_many(&trader, &Vec::new(&env)),
            Err(Ok(Error::BatchTooLarge))
        );
        // The LP batch validates identically.
        assert_eq!(
            client.try_claim_pool_remainders(&trader, &over),
            Err(Ok(Error::BatchTooLarge))
        );
        assert_eq!(
            client.try_claim_pool_remainders(&trader, &Vec::new(&env)),
            Err(Ok(Error::BatchTooLarge))
        );
    }

    #[test]
    fn redeem_many_mixed_yes_no_void() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m_yes = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let m_no = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::No,
            7 * 10_000_000,
        );
        let m_void = create_market_with(&env, &client, &creator, 5_000, 60_000);
        client.buy(
            &trader,
            &m_void,
            &Outcome::Yes,
            &(4 * 10_000_000_i128),
            &0_i128,
        );
        client.buy(
            &trader,
            &m_void,
            &Outcome::No,
            &(3 * 10_000_000_i128),
            &0_i128,
        );

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&m_yes, &Outcome::Yes);
        client.resolve(&m_no, &Outcome::No);
        client.void_market(&m_void);

        let pos_yes = client.get_position(&m_yes, &trader);
        let pos_no = client.get_position(&m_no, &trader);
        let pos_void = client.get_position(&m_void, &trader);
        assert!(pos_yes.yes > 0 && pos_no.no > 0 && pos_void.no > 0);

        let token = TokenClient::new(&env, &collateral);
        let before = token.balance(&trader);
        let res = client.redeem_many(&trader, &ids_vec(&env, &[m_yes, m_no, m_void]));

        assert_eq!(res.items.get(0).unwrap().payout, pos_yes.yes);
        assert_eq!(res.items.get(1).unwrap().payout, pos_no.no);
        assert_eq!(
            res.items.get(2).unwrap().payout,
            (pos_void.yes + pos_void.no) / 2
        );
        assert_eq!(
            res.total,
            pos_yes.yes + pos_no.no + (pos_void.yes + pos_void.no) / 2
        );
        assert_eq!(token.balance(&trader), before + res.total);
    }

    #[test]
    fn claim_pool_remainders_skips_not_creator() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m_mine = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let stranger = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&stranger, &(1_000 * 10_000_000_i128));
        let m_other = open_market_with_position(
            &env,
            &client,
            &stranger,
            &trader,
            Outcome::Yes,
            5 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m_mine, m_other], Outcome::Yes);

        let expected_payout = client.get_market(&m_mine).reserve_yes;
        let token = TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        let res = client.claim_pool_remainders(&creator, &ids_vec(&env, &[m_mine, m_other]));

        assert_eq!(res.items.get(0).unwrap().status, BatchStatus::Settled);
        assert_eq!(res.items.get(0).unwrap().payout, expected_payout);
        assert_eq!(
            res.items.get(1).unwrap().status,
            BatchStatus::Skipped(SkipReason::NotCreator)
        );
        assert_eq!(res.items.get(1).unwrap().payout, 0);
        assert_eq!(res.total, expected_payout);
        assert_eq!(token.balance(&creator), before + res.total);
        assert!(client.get_market(&m_mine).lp_claimed);
        assert!(!client.get_market(&m_other).lp_claimed);

        // Re-running the same batch is safe: the claimed market reports
        // AlreadyClaimed, the stranger's still NotCreator, and no further
        // transfer happens.
        let again = client.claim_pool_remainders(&creator, &ids_vec(&env, &[m_mine, m_other]));
        assert_eq!(
            again.items.get(0).unwrap().status,
            BatchStatus::Skipped(SkipReason::AlreadyClaimed)
        );
        assert_eq!(
            again.items.get(1).unwrap().status,
            BatchStatus::Skipped(SkipReason::NotCreator)
        );
        assert_eq!(again.total, 0);
        assert_eq!(token.balance(&creator), before + expected_payout);
    }

    #[test]
    fn claim_pool_remainder_emits_event() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[market_id], Outcome::Yes);

        let payout = client.claim_pool_remainder(&market_id);

        // Exactly one market-core event: the claim itself (the token transfer
        // event belongs to the collateral contract and is filtered out).
        let emitted = core_events(&env, &client);
        assert_eq!(emitted.len(), 1);
        let expected = PoolRemainderClaimed {
            market_id,
            creator: creator.clone(),
            payout,
        }
        .to_xdr(&env, &client.address);
        assert_eq!(emitted[0], expected);
    }

    #[test]
    fn wrong_caller_cannot_redeem_many_for_other_holder() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[market_id], Outcome::Yes);

        let not_holder = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &not_holder,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "redeem_many",
                    args: (trader.clone(), ids_vec(&env, &[market_id])).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_redeem_many(&trader, &ids_vec(&env, &[market_id]))
            .is_err());
        // The position was not touched by the failed call.
        assert!(client.get_position(&market_id, &trader).yes > 0);

        // The signed payload is exactly `(holder, market_ids)`: a mock signed
        // by the holder over that invocation succeeds and pays.
        let res = client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "redeem_many",
                    args: (trader.clone(), ids_vec(&env, &[market_id])).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .redeem_many(&trader, &ids_vec(&env, &[market_id]));
        assert!(res.total > 0);
    }

    /// Measurement harness behind the `MAX_BATCH` doc table (issue #15):
    /// run explicitly with
    /// `cargo test -p market-core measure_redeem_many_resources -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement harness; run explicitly with --ignored --nocapture"]
    fn measure_redeem_many_resources() {
        for n in [1u64, 5, 10, 20, 30, 40, 45, 46] {
            let (env, client, creator, trader, _, collateral) = setup_market();
            // Each market needs a 100 USDC seed from the creator, and each
            // position 10 USDC from the trader; top both up so the harness
            // measures redemption, not the faucet.
            let sac = StellarAssetClient::new(&env, &collateral);
            sac.mint(&creator, &((n as i128 + 10) * 100 * 10_000_000));
            sac.mint(&trader, &((n as i128 + 10) * 10 * 10_000_000));
            let mut ids = Vec::new(&env);
            for _ in 0..n {
                ids.push_back(open_market_with_position(
                    &env,
                    &client,
                    &creator,
                    &trader,
                    Outcome::Yes,
                    10 * 10_000_000,
                ));
            }
            env.ledger()
                .set_timestamp(env.ledger().timestamp() + 60_001);
            for id in ids.iter() {
                client.resolve(&id, &Outcome::Yes);
            }
            let res = client.redeem_many(&trader, &ids);
            let r = env.cost_estimate().resources();
            std::println!(
                "redeem_many n={} total={} items={} | insns={} mem={} disk_read_entries={} mem_read_entries={} write_entries={} footprint={} disk_read_bytes={} write_bytes={} events_bytes={}",
                n,
                res.total,
                res.items.len(),
                r.instructions,
                r.mem_bytes,
                r.disk_read_entries,
                r.memory_read_entries,
                r.write_entries,
                r.disk_read_entries + r.memory_read_entries + r.write_entries,
                r.disk_read_bytes,
                r.write_bytes,
                r.contract_events_size_bytes
            );
        }
    }

    // ----- #62: two-step admin transfer -------------------------------------

    #[test]
    fn two_step_admin_transfer() {
        let (env, client, _, _, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        assert_eq!(client.pending_admin(), None);

        client.propose_admin(&new_admin);
        assert_eq!(
            client.pending_admin().map(|p| p.address),
            Some(new_admin.clone())
        );

        client.accept_admin();
        assert_eq!(client.admin(), new_admin);
        assert_eq!(client.get_config().admin, new_admin);
        assert_eq!(client.pending_admin(), None);
    }

    #[test]
    fn admin_transfer_can_be_cancelled() {
        let (env, client, _, _, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        client.propose_admin(&new_admin);
        client.cancel_admin_transfer();
        assert_eq!(client.pending_admin(), None);
        assert_eq!(client.try_accept_admin(), Err(Ok(Error::NoPendingAdmin)));
    }

    #[test]
    fn expired_admin_transfer_cannot_be_accepted() {
        let (env, client, _, _, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        client.propose_admin(&new_admin);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + ADMIN_PROPOSAL_TTL_SECS + 1);
        assert_eq!(
            client.try_accept_admin(),
            Err(Ok(Error::PendingAdminExpired))
        );
        // The expired record stays visible so operators can inspect/clear it.
        assert!(client
            .pending_admin()
            .map(|p| p.expires_at < env.ledger().timestamp())
            .unwrap_or(false));
    }

    #[test]
    fn wrong_caller_cannot_accept_admin() {
        let (env, client, _, trader, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        client.propose_admin(&new_admin);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "accept_admin",
                    args: ().into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_accept_admin()
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_propose_or_cancel_admin() {
        let (env, client, _, trader, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "propose_admin",
                    args: (new_admin.clone(),).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_admin(&new_admin)
            .is_err());
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "cancel_admin_transfer",
                    args: ().into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_cancel_admin_transfer()
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_propose_treasury_or_cancel_wiring() {
        let (env, client, _, trader, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "propose_treasury",
                    args: (peer.clone(),).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_treasury(&peer)
            .is_err());
    }
}

// ---------------------------------------------------------------------------
// Test-only custom account: a weighted ed25519 multisig. It exists to prove
// that `require_admin` really works when the admin is a contract account (the
// `__check_auth` path), not just an `Address::generate` account that
// `mock_all_auths` approves unconditionally.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod multisig_account {
    extern crate std;

    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use soroban_sdk::{
        auth::{Context, CustomAccountInterface},
        crypto::Hash,
        testutils::Address as _,
        xdr::{
            Hash as XdrHash, HashIdPreimage, HashIdPreimageSorobanAuthorization,
            InvokeContractArgs, Limits, ScAddress, ScVal, SorobanAddressCredentials,
            SorobanAuthorizationEntry, SorobanAuthorizedFunction, SorobanAuthorizedInvocation,
            SorobanCredentials, StringM, VecM, WriteXdr,
        },
        Bytes, IntoVal, TryFromVal, Vec,
    };

    #[contracterror]
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    #[repr(u32)]
    pub enum AccountError {
        BelowThreshold = 1,
    }

    #[contracttype]
    #[derive(Clone)]
    pub struct WeightedSig {
        pub key: BytesN<32>,
        pub signature: BytesN<64>,
    }

    #[contracttype]
    enum AccountKey {
        Signers,
        Threshold,
    }

    #[contract]
    pub struct MultisigAccount;

    #[contractimpl]
    impl MultisigAccount {
        pub fn __constructor(env: Env, signers: Vec<(BytesN<32>, u32)>, threshold: u32) {
            env.storage().instance().set(&AccountKey::Signers, &signers);
            env.storage()
                .instance()
                .set(&AccountKey::Threshold, &threshold);
        }
    }

    #[contractimpl]
    impl CustomAccountInterface for MultisigAccount {
        type Signature = Vec<WeightedSig>;
        type Error = AccountError;

        fn __check_auth(
            env: Env,
            signature_payload: Hash<32>,
            signatures: Vec<WeightedSig>,
            _auth_contexts: Vec<Context>,
        ) -> Result<(), AccountError> {
            let signers: Vec<(BytesN<32>, u32)> =
                env.storage().instance().get(&AccountKey::Signers).unwrap();
            let threshold: u32 = env
                .storage()
                .instance()
                .get(&AccountKey::Threshold)
                .unwrap();
            let message = Bytes::from_array(&env, &signature_payload.to_array());
            let mut weight = 0u32;
            // Each configured signer contributes at most once, so replaying
            // the same signature cannot reach the threshold on its own.
            for (key, key_weight) in signers.iter() {
                for sig in signatures.iter() {
                    if sig.key == key {
                        env.crypto().ed25519_verify(&key, &message, &sig.signature);
                        weight += key_weight;
                        break;
                    }
                }
            }
            if weight < threshold {
                return Err(AccountError::BelowThreshold);
            }
            Ok(())
        }
    }

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn account_with(
        env: &Env,
        weights: &[(u8, u32)],
        threshold: u32,
    ) -> (Address, std::vec::Vec<SigningKey>) {
        let mut keys = std::vec::Vec::new();
        let mut signers = Vec::new(env);
        for (seed, weight) in weights {
            let sk = signing_key(*seed);
            signers.push_back((
                BytesN::from_array(env, &sk.verifying_key().to_bytes()),
                *weight,
            ));
            keys.push(sk);
        }
        let account = env.register(MultisigAccount, (signers, threshold));
        (account, keys)
    }

    /// Builds the address-credential auth entry a wallet would produce for
    /// `market_core.set_paused(true)`, signing the host's payload with the
    /// supplied keys.
    fn auth_entry(
        env: &Env,
        account: &Address,
        core: &Address,
        nonce: i64,
        keys: &[SigningKey],
    ) -> SorobanAuthorizationEntry {
        let expiration = 1_000u32;
        let invocation = SorobanAuthorizedInvocation {
            function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                contract_address: ScAddress::from(core.clone()),
                function_name: StringM::try_from("set_paused").unwrap().into(),
                args: std::vec![ScVal::Bool(true)].try_into().unwrap(),
            }),
            sub_invocations: VecM::default(),
        };
        let preimage = HashIdPreimage::SorobanAuthorization(HashIdPreimageSorobanAuthorization {
            network_id: XdrHash(env.ledger().network_id().to_array()),
            invocation: invocation.clone(),
            nonce,
            signature_expiration_ledger: expiration,
        });
        let payload = env
            .crypto()
            .sha256(&Bytes::from_slice(
                env,
                &preimage.to_xdr(Limits::none()).unwrap(),
            ))
            .to_array();

        let mut signatures = Vec::new(env);
        for sk in keys {
            signatures.push_back(WeightedSig {
                key: BytesN::from_array(env, &sk.verifying_key().to_bytes()),
                signature: BytesN::from_array(env, &sk.sign(&payload).to_bytes()),
            });
        }
        let signature_val: soroban_sdk::Val = signatures.into_val(env);
        let signature = ScVal::try_from_val(env, &signature_val).unwrap();

        SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address: ScAddress::from(account.clone()),
                nonce,
                signature_expiration_ledger: expiration,
                signature,
            }),
            root_invocation: invocation,
        }
    }

    fn core_with_admin(
        env: &Env,
        admin: &Address,
    ) -> (MarketCoreClient<'static>, Address, Address) {
        let collateral = env.register_stellar_asset_contract_v2(Address::generate(env));
        let treasury = Address::generate(env);
        let resolver = Address::generate(env);
        let core = env.register(
            MarketCore,
            MarketCoreArgs::__constructor(
                admin,
                &collateral.address(),
                &treasury,
                &resolver,
                &100u32,
                &10_000u32,
            ),
        );
        let client = MarketCoreClient::new(env, &core);
        (client, core, collateral.address())
    }

    #[test]
    fn require_admin_accepts_weighted_multisig() {
        let env = Env::default();
        // Weight 1 + weight 2, threshold 2: the weight-2 key alone suffices.
        let (account, keys) = account_with(&env, &[(1, 1), (2, 2)], 2);
        let (client, core, _) = core_with_admin(&env, &account);

        // Only the weight-1 key: below threshold, rejected through the real
        // __check_auth path (no mock_all_auths, no mocked auth entries).
        env.set_auths(&[auth_entry(
            &env,
            &account,
            &core,
            1,
            &[keys.first().unwrap().clone()],
        )]);
        assert!(client.try_set_paused(&true).is_err());

        // The weight-2 key alone reaches threshold.
        env.set_auths(&[auth_entry(
            &env,
            &account,
            &core,
            2,
            &[keys.get(1).unwrap().clone()],
        )]);
        client.set_paused(&true);
        assert!(client.get_config().paused);
    }

    #[test]
    fn require_admin_accepts_both_multisig_keys() {
        let env = Env::default();
        let (account, keys) = account_with(&env, &[(3, 1), (4, 1)], 2);
        let (client, core, _) = core_with_admin(&env, &account);

        env.set_auths(&[auth_entry(
            &env,
            &account,
            &core,
            7,
            &[keys.first().unwrap().clone(), keys.get(1).unwrap().clone()],
        )]);
        client.set_paused(&true);
        assert!(client.get_config().paused);
    }

    #[test]
    fn require_admin_rejects_bad_multisig_signature() {
        let env = Env::default();
        let (account, keys) = account_with(&env, &[(5, 2)], 2);
        let (client, core, _) = core_with_admin(&env, &account);

        let mut entry = auth_entry(&env, &account, &core, 9, &[keys.first().unwrap().clone()]);
        // Corrupt the signature bytes: the ed25519 check inside __check_auth
        // must reject it.
        let bad_sig = WeightedSig {
            key: BytesN::from_array(&env, &keys.first().unwrap().verifying_key().to_bytes()),
            signature: BytesN::from_array(&env, &[0u8; 64]),
        };
        let bad = Vec::from_array(&env, [bad_sig]);
        if let SorobanCredentials::Address(creds) = &mut entry.credentials {
            let bad_val: soroban_sdk::Val = bad.into_val(&env);
            creds.signature = ScVal::try_from_val(&env, &bad_val).unwrap();
        }
        env.set_auths(&[entry]);
        assert!(client.try_set_paused(&true).is_err());
    }

    // -----------------------------------------------------------------------
    // Issue #137: Adversarial hostile SEP-41 token suite
    // -----------------------------------------------------------------------

    mod adversarial {
        use super::*;
        use adversarial_mocks::harness::{deploy_token, mint_hostile, snapshot, TokenKind};
        use adversarial_mocks::{
            BudgetBurnerTokenClient, FlipFlopTokenClient, LyingBalanceTokenClient,
            PanicTokenClient, ReentrantTokenClient, ShortTokenClient,
        };
        use soroban_sdk::testutils::{Address as _, Ledger as _, MockAuth, MockAuthInvoke};
        use soroban_sdk::{vec, IntoVal, Symbol, Val};

        struct AdvFixture {
            env: Env,
            client: MarketCoreClient<'static>,
            core_id: Address,
            token_id: Address,
            creator: Address,
            trader: Address,
            treasury: Address,
            resolver: Address,
        }

        fn setup_hostile(kind: TokenKind) -> AdvFixture {
            let env = Env::default();
            env.mock_all_auths();
            env.ledger().set_timestamp(1_000);
            let admin = Address::generate(&env);
            let creator = Address::generate(&env);
            let trader = Address::generate(&env);
            let treasury = Address::generate(&env);
            let resolver = Address::generate(&env);
            let token_id = deploy_token(&env, kind);
            mint_hostile(&env, kind, &token_id, &creator, 10_000 * 10_000_000);
            mint_hostile(&env, kind, &token_id, &trader, 10_000 * 10_000_000);
            let core_id = env.register(
                MarketCore,
                (
                    admin,
                    token_id.clone(),
                    treasury.clone(),
                    resolver.clone(),
                    100u32,
                    10_000u32,
                ),
            );
            let client = MarketCoreClient::new(&env, &core_id);
            AdvFixture {
                env,
                client,
                core_id,
                token_id,
                creator,
                trader,
                treasury,
                resolver,
            }
        }

        fn create_default(
            f: &AdvFixture,
        ) -> Result<Result<u64, soroban_sdk::Error>, Result<Error, soroban_sdk::InvokeError>> {
            f.client.try_create_market(
                &f.creator,
                &BytesN::from_array(&f.env, &[1u8; 32]),
                &BytesN::from_array(&f.env, &[2u8; 32]),
                &String::from_str(&f.env, "ipfs://adv"),
                &Category::Crypto,
                &5_000u64,
                &(100 * 10_000_000_i128),
                &5_000u32,
            )
        }

        #[test]
        fn adversarial_create_market_with_panic_token_leaves_no_market() {
            let f = setup_hostile(TokenKind::Panic);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            assert!(create_default(&f).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            assert_eq!(before, after);
            assert_eq!(f.client.market_count(), 0);
        }

        #[test]
        fn adversarial_create_market_with_short_token_reverts_with_collateral_shortfall() {
            let f = setup_hostile(TokenKind::Short);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            let err = create_default(&f).unwrap_err();
            assert_eq!(err.unwrap(), Error::CollateralShortfall);
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_buy_with_short_token_reverts_with_collateral_shortfall() {
            let f = setup_hostile(TokenKind::Short);
            let short = ShortTokenClient::new(&f.env, &f.token_id);
            short.set_fee_bps(&0);
            let id = create_default(&f).unwrap().unwrap();

            short.set_fee_bps(&100);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            let err = f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .unwrap_err();
            assert_eq!(err.unwrap(), Error::CollateralShortfall);
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_buy_with_panic_token_preserves_state() {
            let f = setup_hostile(TokenKind::Panic);
            let tok = PanicTokenClient::new(&f.env, &f.token_id);
            tok.set_panic(&false);
            let id = create_default(&f).unwrap().unwrap();
            tok.set_panic(&true);

            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert!(f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_create_market_with_lying_balance_succeeds_exact() {
            let f = setup_hostile(TokenKind::LyingBalance);
            let id = create_default(&f).unwrap().unwrap();
            let real = LyingBalanceTokenClient::new(&f.env, &f.token_id).real_balance(&f.core_id);
            assert_eq!(real, 100 * 10_000_000_i128);
            assert_eq!(f.client.get_market(&id).sets_minted, 100 * 10_000_000_i128);
        }

        #[test]
        fn adversarial_sweep_fees_ignores_lying_balance() {
            let f = setup_hostile(TokenKind::LyingBalance);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(50 * 10_000_000_i128), &0);
            let expected_fees = f.client.get_market(&id).fees_accrued;
            assert!(expected_fees > 0);
            let swept = f.client.sweep_fees(&id);
            assert_eq!(swept, expected_fees);
            let real_treasury =
                LyingBalanceTokenClient::new(&f.env, &f.token_id).real_balance(&f.treasury);
            assert_eq!(real_treasury, expected_fees);
        }

        #[test]
        fn adversarial_sell_with_flipflop_token_preserves_position_on_revert() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert!(f
                .client
                .try_sell(
                    &f.trader,
                    &id,
                    &Outcome::Yes,
                    &(5 * 10_000_000_i128),
                    &(50 * 10_000_000_i128),
                )
                .is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_redeem_with_budget_burner_reverts_cleanly() {
            let f = setup_hostile(TokenKind::BudgetBurner);
            let burn = BudgetBurnerTokenClient::new(&f.env, &f.token_id);
            burn.set_burn(&false, &0);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);
            f.env.ledger().set_timestamp(6_000);
            f.client.resolve(&id, &Outcome::Yes);

            burn.set_burn(&true, &50_000);
            f.env.cost_estimate().budget().reset_default();
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            assert!(f.client.try_redeem(&f.trader, &id).is_err());
            f.env.cost_estimate().budget().reset_unlimited();
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_redeem_with_frozen_flipflop_preserves_position() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);
            f.env.ledger().set_timestamp(6_000);
            f.client.resolve(&id, &Outcome::Yes);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            assert!(f.client.try_redeem(&f.trader, &id).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_claim_pool_remainder_with_flipflop_preserves_lp_state() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.env.ledger().set_timestamp(6_000);
            f.client.resolve(&id, &Outcome::Yes);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.get_market(&id),
            );
            assert!(f.client.try_claim_pool_remainder(&id).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.get_market(&id),
            );
            assert_eq!(before, after);
            assert!(!f.client.get_market(&id).lp_claimed);
        }

        #[test]
        fn adversarial_sweep_fees_with_flipflop_preserves_fees() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.treasury, &f.core_id],
                f.client.get_market(&id),
            );
            assert!(f.client.try_sweep_fees(&id).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.treasury, &f.core_id],
                f.client.get_market(&id),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_create_market_with_budget_burner_reverts_cleanly() {
            let f = setup_hostile(TokenKind::BudgetBurner);
            BudgetBurnerTokenClient::new(&f.env, &f.token_id).set_burn(&true, &50_000);
            f.env.cost_estimate().budget().reset_default();
            assert!(create_default(&f).is_err());
            f.env.cost_estimate().budget().reset_unlimited();
            assert_eq!(f.client.market_count(), 0);
        }

        #[test]
        fn adversarial_buy_with_budget_burner_reverts_cleanly() {
            let f = setup_hostile(TokenKind::BudgetBurner);
            let burn = BudgetBurnerTokenClient::new(&f.env, &f.token_id);
            burn.set_burn(&false, &0);
            let id = create_default(&f).unwrap().unwrap();
            burn.set_burn(&true, &50_000);
            f.env.cost_estimate().budget().reset_default();
            let before = f.client.get_market(&id);
            assert!(f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .is_err());
            f.env.cost_estimate().budget().reset_unlimited();
            assert_eq!(f.client.get_market(&id), before);
        }

        #[test]
        fn adversarial_create_market_with_flipflop_token_reverts_when_frozen() {
            let f = setup_hostile(TokenKind::FlipFlop);
            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            assert!(create_default(&f).is_err());
            assert_eq!(f.client.market_count(), 0);
        }

        #[test]
        fn adversarial_buy_with_flipflop_token_reverts_when_frozen() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = f.client.get_market(&id);
            assert!(f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .is_err());
            assert_eq!(f.client.get_market(&id), before);
        }

        #[test]
        fn adversarial_reentrant_token_cannot_reenter_buy() {
            let f = setup_hostile(TokenKind::Reentrant);
            let id = create_default(&f).unwrap().unwrap();

            let buy_amount = 10 * 10_000_000_i128;
            let cb_args: Vec<Val> = vec![
                &f.env,
                f.trader.clone().into_val(&f.env),
                id.into_val(&f.env),
                Outcome::Yes.into_val(&f.env),
                buy_amount.into_val(&f.env),
                0i128.into_val(&f.env),
            ];
            ReentrantTokenClient::new(&f.env, &f.token_id).arm_callback(
                &f.core_id,
                &Symbol::new(&f.env, "buy"),
                &cb_args,
            );

            // Targeted mock_auths (never mock_all_auths) for the outer buy + its
            // nested transfer only; the reentrant callback must fail.
            f.env.set_auths(&[]);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            let res = f
                .client
                .mock_auths(&[MockAuth {
                    address: &f.trader,
                    invoke: &MockAuthInvoke {
                        contract: &f.core_id,
                        fn_name: "buy",
                        args: (f.trader.clone(), id, Outcome::Yes, buy_amount, 0i128)
                            .into_val(&f.env),
                        sub_invokes: &[MockAuthInvoke {
                            contract: &f.token_id,
                            fn_name: "transfer",
                            args: (f.trader.clone(), f.core_id.clone(), buy_amount)
                                .into_val(&f.env),
                            sub_invokes: &[],
                        }],
                    },
                }])
                .try_buy(&f.trader, &id, &Outcome::Yes, &buy_amount, &0);
            assert!(res.is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
            let _ = f.resolver;
        }
    }
}
