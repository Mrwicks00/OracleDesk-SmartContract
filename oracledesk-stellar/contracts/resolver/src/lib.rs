#![no_std]

pub mod bounds;
pub mod ttl;

#[cfg(test)]
extern crate std;

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, token, xdr::ToXdr, Address,
    Bytes, BytesN, Env, Map, Symbol, Vec,
};

// market-core is imported from its compiled wasm rather than as a normal
// Cargo path dependency: `#[contractimpl]` exports every contract entrypoint
// as a `#[no_mangle]` wasm symbol, and a crate's wasm build merges in *all*
// contract functions reachable through its dependency graph (soroban-sdk's
// own docs on `#[contract]` note this). Depending on the market-core crate
// directly made `resolver`'s wasm build fail with "symbol `__constructor`
// multiply defined" — both contracts define one. `contractimport!` instead
// generates client bindings from the wasm's interface spec, with no such
// collision. See `docs/adr/0002-cross-contract-calls.md`; regenerating
// `market_core.wasm` here after a market-core change is a `make build` step.
#[allow(clippy::too_many_arguments)]
mod market_core {
    soroban_sdk::contractimport!(file = "market_core.wasm");
}
use market_core::Client as MarketCoreClient;

// ─── Cross-contract call helpers (#293 / ADR 0006) ───────────────────────────

/// Base discriminant for resolver error codes (ADR 0006: 1001..=1999).
pub const RESOLVER_ERROR_BASE: u32 = 1000;

/// Map a market-core error to the resolver's cross-contract error range.
fn map_market_core_error(e: market_core::Error) -> Error {
    use market_core::Error as M;
    match e {
        M::MarketNotFound => Error::MarketCoreMarketNotFound,
        M::NotFinal => Error::MarketCoreNotFinal,
        M::MarketNotOpen => Error::MarketCoreMarketNotOpen,
        M::MarketClosed => Error::MarketCoreMarketClosed,
        M::InsufficientLiquidity => Error::MarketCoreInsufficientLiquidity,
        M::InsufficientShares => Error::MarketCoreInsufficientShares,
        M::AlreadyClaimed => Error::MarketCoreAlreadyClaimed,
        M::NothingToRedeem => Error::MarketCoreNothingToRedeem,
        M::InvalidAmount => Error::MarketCoreInvalidAmount,
        M::Overflow => Error::MarketCoreOverflow,
        M::SlippageExceeded => Error::MarketCoreSlippageExceeded,
        _ => Error::MarketCoreCallFailed,
    }
}

/// Unwrap a cross-contract call result into the resolver's error type.
///
/// soroban-sdk 27 `try_*` clients return `Result<Result<T, ConversionError>,
/// Result<ContractError, InvokeError>>`: a return-value conversion failure is
/// the inner `Err`, and a contract error is the outer `Err(Ok(_))`.
fn core_call<T>(
    r: Result<
        Result<T, soroban_sdk::ConversionError>,
        Result<market_core::Error, soroban_sdk::InvokeError>,
    >,
) -> Result<T, Error> {
    match r {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(_)) => Err(Error::MarketCoreCallFailed),
        Err(Ok(e)) => Err(map_market_core_error(e)),
        Err(Err(_)) => Err(Error::MarketCoreCallFailed),
    }
}

/// Unwrap a reasoning-registry cross-contract call.
///
/// Same soroban-sdk 27 `try_*` shape as `core_call`; any failure is opaque to
/// the caller, so the error payloads are not inspected.
fn registry_call<T, E>(
    r: Result<Result<T, soroban_sdk::ConversionError>, Result<E, soroban_sdk::InvokeError>>,
) -> Result<T, Error> {
    match r {
        Ok(Ok(v)) => Ok(v),
        _ => Err(Error::RegistryCallFailed),
    }
}

/// Convert the shared `Outcome` (Yes/No only) to the market-core imported
/// `Outcome`. `Invalid` never reaches here: it is routed to `void_market`.
fn to_core_outcome(o: &Outcome) -> market_core::Outcome {
    match o {
        Outcome::Yes => market_core::Outcome::Yes,
        Outcome::No => market_core::Outcome::No,
    }
}

// The resolution-spec surface is XDR-consensus-critical (`resolution_hash =
// sha256(spec.to_xdr())`), so its definitions now live in the shared
// `oracledesk-types` crate rather than being duplicated per contract. Re-export
// them so existing `resolver::PriceConfig` etc. paths (and `scripts/spec-hash`)
// keep working.
pub use oracledesk_types::{
    CommitteeRef, DisputableSignerConfig, Escalation, FallbackAuthority, HybridConfig,
    HybridConfigV2, OracleAsset, Outcome, PriceConfig, PriceData, PriceDirection, ResolutionSpec,
    ResolutionSpecV2, SignerConfig, WeightedKey, WeightedKeyConfig,
};

#[allow(clippy::too_many_arguments)]
mod reasoning_registry {
    soroban_sdk::contractimport!(file = "reasoning_registry.wasm");
}
use reasoning_registry::Client as RegistryClient;

const BUMP_THRESHOLD: u32 = 30 * 17_280;
const BUMP_TO: u32 = 60 * 17_280;

/// How long a pending admin proposal stays acceptable. Kept short so a
/// mistyped or abandoned handover cannot linger as a live takeover path.
pub const ADMIN_PROPOSAL_TTL_SECS: u64 = 7 * 86_400;

/// Most keys a weighted committee may hold. Bounds registration (O(n^2)
/// duplicate check) and the per-call signature scan.
pub const MAX_WEIGHTED_SIGNERS: u32 = 32;
/// Most signatures one `submit_signatures` call accepts. A committee cannot
/// contribute more than `MAX_WEIGHTED_SIGNERS` distinct valid signatures, so a
/// larger batch is never useful; the recorded budget test
/// (`max_sigs_per_call_budget`) shows this size stays far below the 400M
/// instruction / 40 MiB transaction limits.
pub const MAX_SIGS_PER_CALL: u32 = MAX_WEIGHTED_SIGNERS;
/// Domain tag of the message weighted-key signers sign (20 bytes).
const ATTEST_DOMAIN: &[u8] = b"oracledesk-attest-v1";
/// Domain tag of the v2 attestation message (issue #326), which can carry
/// [`AttestedOutcome::Invalid`]. Same length as v1, so a v1 message can never
/// be mistaken for a v2 one: the tags differ in their last byte.
const ATTEST_DOMAIN_V2: &[u8] = b"oracledesk-attest-v2";
/// Explicit version byte following [`ATTEST_DOMAIN_V2`], so a future v3 stays
/// parseable from the message prefix alone.
const ATTEST_VERSION_V2: u8 = 2;
/// Most TWAP grid slots `snapshot_twap_samples` reads in one call (issue #321).
/// Bounds the per-call cross-contract footprint; a full 32-slot window is
/// stored in four calls.
pub const MAX_TWAP_SNAPSHOT_READS: u32 = 8;

/// Longest a market may stay unresolved after `close_time` before anyone may
/// void it through [`Resolver::expire_market`]. A compile-time constant on
/// purpose: an admin setter could shorten it and void markets early.
pub const RESOLUTION_GRACE_SECS: u64 = 30 * 86_400;

/// Maximum members a reusable committee registry may have.
pub const MAX_COMMITTEE: u32 = 32;
/// Minimum time-lock delay for proposing and executing committee rotations (1 day).
pub const MIN_ROTATION_DELAY: u64 = 86_400;

// #293: removed duplicate local OracleAsset — the shared type from oracledesk_types is re-exported
// above (line 35). Keeping it here caused E0255 / orphan-impl errors.

/// Grace period for revealing specs before guardian void is allowed (3 days).
pub const REVEAL_GRACE_SECS: u64 = 3 * 86_400;
/// Grace period for oracle recovery before guardian void is allowed (1 day).
pub const ORACLE_GRACE_SECS: u64 = 86_400;
/// Grace period for stalled signers before guardian void is allowed (7 days).
pub const SIGNER_GRACE_SECS: u64 = 7 * 86_400;
/// Maximum number of proposal cancellations per market allowed by the guardian.
pub const MAX_CANCELS_PER_MARKET: u32 = 2;
/// #344: longest delay a [`VetoConfig`] may impose on a guardian act (2 days).
/// A pending act freezes `finalize_signers` and `expire_dispute` until it is
/// executed, dropped or vetoed, so the bound caps that freeze.
pub const MAX_GUARDIAN_DELAY: u64 = 2 * 86_400;
/// Maximum number of feed records a grid lookback may inspect per resolution
/// attempt (issue #26). Bounds the cross-contract calls: a record older than
/// `MAX_LOOKBACK_RECORDS * resolution()` is reported `StalePrice` even when
/// `max_staleness` would still allow it, because resolution is only known at
/// resolve time and the cap cannot be validated at registration.
pub const MAX_LOOKBACK_RECORDS: u32 = 12;

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolutionState {
    Unconfigured,
    SignersPending,
    Finalized,
    /// Voided by [`Resolver::expire_market`] after the resolution deadline.
    Expired,
    /// A bonded dispute is open; finalization is frozen until it settles.
    Disputed,
    HybridPricePending,
    HybridFallbackOpen,
}

impl ResolutionState {
    /// No further reveal, attestation, resolution or void is possible.
    fn is_terminal(self) -> bool {
        matches!(self, Self::Finalized | Self::Expired)
    }
}

/// Which kind of resolution rule a market has *revealed*, as read by
/// [`Resolver::spec_kind`]. `ResolutionState` cannot tell "revealed" from "not
/// revealed": a revealed price or signer market still reads `Unconfigured`
/// until it is finalized, disputed or reset, so the kind is derived from which
/// spec entry exists (#273).
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpecKind {
    /// No spec has been revealed for this market.
    None,
    Price,
    ScaledPrice,
    Twap,
    Signers,
    Disputable,
    WeightedKeys,
    Committee,
    /// A hybrid price-then-signers market, before and after its fallback opens.
    Hybrid,
    /// Extended hybrid with committee or weighted-key fallback (issue #314).
    HybridV2,
}

/// Everything the treasury's pre-trade resolvability check needs, in one
/// cross-contract call (#273).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TradeStatus {
    pub spec: SpecKind,
    pub state: ResolutionState,
    /// market-core `close_time`.
    pub close_time: u64,
    /// `close_time + RESOLUTION_GRACE_SECS`: when `expire_market` becomes callable.
    pub deadline: u64,
    /// A signer proposal is pending (its dispute window may be open).
    pub open_proposal: bool,
}

/// Which resolution path a market was on when it expired.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpiryMode {
    Unrevealed,
    Price,
    Signers,
}

/// Maximum decimal places a [`ScaledPriceConfig`] threshold or a feed's
/// `decimals()` may report. `i128` holds `10^38` but not `10^39`, so any
/// larger scale factor overflows on rescale (issue #26).
pub const MAX_THRESHOLD_DECIMALS: u32 = 38;

/// Decimal-explicit price rule (issue #26, goal 2). Unlike the legacy
/// [`PriceConfig`] — re-exported here from `oracledesk-types`, whose
/// `threshold` is in *feed-native units* and is compared to the raw feed
/// price with no scaling, so every committed legacy hash and meaning is
/// unchanged (ADR 0001) — this struct records
/// `threshold_decimals`, and resolution rescales both the threshold and the
/// feed price to `max(feed_decimals, threshold_decimals)` with checked
/// arithmetic before comparing. A creator who means "$0.20" commits
/// `threshold = 20`, `threshold_decimals = 2` instead of guessing the feed's
/// scale.
///
/// `PriceConfig` and `SignerConfig` deliberately do **not** appear here:
/// PR #176 made `contracts/oracledesk-types` their canonical home and this
/// crate re-exports them (see the `pub use` at the top of this file), so a
/// `resolution_hash` commitment never depends on which crate declared the
/// type. [`ScaledPriceConfig`] stays resolver-local for now for the same
/// reason ADR 0001 can state its append-only rule so precisely — see
/// [`scaled_spec_hash`] for the commitment preimage and
/// `docs/adr/0001-resolution-commitment.md`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaledPriceConfig {
    pub reflector: Address,
    pub asset: OracleAsset,
    pub threshold: i128,
    pub threshold_decimals: u32,
    pub direction: PriceDirection,
    pub max_staleness: u64,
}

/// Hard cap on the grid slots a TWAP resolution attempt reads (issue #27).
/// Bounds the cross-contract `price(asset, ts)` calls the sampling loop may
/// make, so a TWAP market stays inside Soroban's per-transaction CPU budget
/// even when most records in the window are missing (the cap applies to
/// *reads inspected*, not samples found — a window of absent records
/// terminates after this many calls instead of walking the whole grid).
///
/// **Reasoned, not measured.** The issue asks for a value "chosen from
/// measured CPU cost" via `env.cost_estimate()` against the registered
/// wasm; that measurement is not executable in the environment this change
/// landed in (the wasm-hash build gate fails before any test can run, so no
/// cost number is recorded — see `docs/adr/0001-resolution-commitment.md`,
/// "TWAP variant"). 32 is instead taken from the contract's own accepted
/// ceilings: [`MAX_WEIGHTED_SIGNERS`] and [`MAX_COMMITTEE`] are both 32, and
/// the weighted-keys path already verifies up to 32 ed25519 signatures in
/// one call — a cost per item strictly above one bounded cross-contract
/// price read — so a 32-sample TWAP cannot be more expensive than flows the
/// protocol already accepts. Registration rejects `window / resolution()`
/// above this cap outright (`register_twap_spec`), so a compliant feed
/// never hits the resolve-time truncation; the cap only guards against a
/// feed changing `resolution()` after the commitment.
pub const MAX_TWAP_SAMPLES: u32 = 32;

/// Time-weighted-average price rule (issue #27). The market settles on the
/// average of the feed's records over a window ending at `close_time`
/// instead of a single print: a manipulated or anomalous close record can no
/// longer decide the market on its own. Like the legacy [`PriceConfig`] (and
/// unlike [`ScaledPriceConfig`], issue #26) the `threshold` is in
/// feed-native units — the TWAP is a raw-price average — and the committed
/// comparison applies to the floored average (see `twap_outcome` and ADR
/// 0001). `min_samples`/`max_gap` encode how much of the window the feed
/// must actually have filled: resolution is rejected (`StalePrice`) below
/// `min_samples` present records or when any gap — window start to first
/// sample, consecutive samples, or last sample to `close_time` — exceeds
/// `max_gap`.
///
/// Same canonical-home note as [`ScaledPriceConfig`]: this is a
/// resolver-local type committing through a domain-tagged preimage
/// ([`twap_spec_hash`]) because PR #176 froze `oracledesk-types`'
/// `ResolutionSpec` as the shared enum router and treasury consume; the
/// append-into-types-crate follow-up is recorded in ADR 0001.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TwapConfig {
    pub reflector: Address,
    pub asset: OracleAsset,
    pub threshold: i128,
    pub direction: PriceDirection,
    pub window: u64,
    pub min_samples: u32,
    pub max_gap: u64,
}

/// Legacy proposal shape, stored under [`DataKey::Proposal`]. Only read (as a
/// fallback) by resolvers that inherited state from before `AttestedOutcome`;
/// see [`SignerProposalV2`] and `docs/adr/0003-attested-outcome-migration.md`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerProposal {
    pub outcome: Outcome,
    pub proposed_at: u64,
}

/// What a signer attests to. Resolver-local so market-core's `Outcome` (and
/// the vendored `market_core.wasm`) never gains an `Invalid` variant: an
/// `Invalid` proposal finalizes through market-core's `void_market` instead
/// of `resolve`. Never part of a `ResolutionSpec`, so commitment hashes are
/// unaffected (ADR 0001).
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttestedOutcome {
    Yes,
    No,
    /// The question is ambiguous or unanswerable; finalizing voids the market.
    Invalid,
}

impl AttestedOutcome {
    /// The market-core outcome this settles to; `None` for `Invalid` (void).
    fn to_market(self) -> Option<Outcome> {
        match self {
            Self::Yes => Some(Outcome::Yes),
            Self::No => Some(Outcome::No),
            Self::Invalid => None,
        }
    }

    fn from_market(outcome: &Outcome) -> Self {
        match outcome {
            Outcome::Yes => Self::Yes,
            Outcome::No => Self::No,
        }
    }
}

/// The pending proposal of a signer-mode market, stored under
/// [`DataKey::ProposalV2`].
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignerProposalV2 {
    pub outcome: AttestedOutcome,
    pub proposed_at: u64,
}

/// A price read pinned by [`Resolver::snapshot_price`] so resolution survives
/// the oracle aging the `close_time` record out of its history.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceSnapshot {
    pub data: PriceData,
    pub taken_at: u64,
    pub taken_by: Address,
}

/// What part, if any, an address (or one of its registered Ed25519 keys)
/// plays in resolving a market, as reported by [`Resolver::resolution_role`]
/// (issue #322). The reasoning registry uses it to accept `Resolve` traces
/// only from a market's resolution signers.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolutionRole {
    None,
    /// Listed in the market's `SignerConfig` (Signers, Disputable, or a
    /// hybrid's signer fallback).
    Signer,
    /// Member of the committee epoch bound to the market.
    CommitteeMember(u32),
    /// One of the supplied keys is in the market's weighted-key set; carries
    /// that key's weight.
    WeightedKey(u32),
    /// The resolver admin (guardian), for markets where `who` is not a signer.
    Guardian,
}

/// One TWAP grid slot's answer (issue #321): the record the feed returned for
/// the slot query, or `Missing` when it returned none. Stored by
/// `snapshot_twap_samples` and replayed by `twap_outcome` in place of a live
/// read, so stored and live slots are interchangeable.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TwapSlot {
    Missing,
    Record(PriceData),
}

/// The grid record and feed decimals pinned for a [`ScaledPriceConfig`]
/// market by `snapshot_price` (issue #321). Pinning `feed_decimals` means a
/// feed that later changes `decimals()` cannot alter the rescaled comparison.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScaledSnapshot {
    pub data: PriceData,
    pub feed_decimals: u32,
    pub taken_at: u64,
    pub taken_by: Address,
}

/// The escalation authority's ruling. `Invalid` voids the market.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Verdict {
    Yes,
    No,
    Invalid,
}

/// An escrowed bond. `payee` is `None` while the dispute is open and the
/// recipient once it is settled; the bond leaves escrow only through the
/// permissionless `claim_dispute_bond` (a pull, so a payee that cannot receive
/// the token can never block settlement).
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dispute {
    pub disputer: Address,
    pub bond: i128,
    /// Collateral token snapshotted at dispute time so the refund uses the
    /// same token even if market-core's collateral ever changes.
    pub token: Address,
    pub opened_at: u64,
    pub payee: Option<Address>,
}

/// Reusable committee managed by an admin under time-locked rotation rules.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Committee {
    pub admin: Address,
    pub members: Vec<Address>,
    pub threshold: u32,
    pub epoch: u32,
    pub rotation_delay: u64,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleKind {
    Price,
    Signers,
    WeightedKeys,
    SignersDisputable,
    Committee,
    Hybrid,
    ScaledPrice,
    Twap,
}

/// A proposed rotation of committee members/threshold waiting for its delay.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingRotation {
    pub members: Vec<Address>,
    pub threshold: u32,
    pub executable_at: u64,
}

/// Evidence policy governing whether attestation evidence is required.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidencePolicy {
    Disabled,
    Optional,
    Required,
}

/// Stored link connecting an attestation to a reasoning registry trace.
/// `outcome` was a market-core `Outcome` before `Invalid` attestations; the
/// two enums encode `Yes`/`No` identically, so earlier entries still decode.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttestationEvidence {
    pub signer: Address,
    pub outcome: AttestedOutcome,
    pub trace_id: u64,
    pub trace_hash: BytesN<32>,
    pub attested_at: u64,
}

/// Reason code constraining guardian interventions.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardianReason {
    /// Past close_time + REVEAL_GRACE_SECS, no spec revealed.
    UnrevealedSpec,
    /// Price mode, past close_time + ORACLE_GRACE_SECS, price feed unavailable or stale.
    OracleUnavailable,
    /// Signer mode, past close_time + SIGNER_GRACE_SECS, no proposal.
    SignersStalled,
    /// Proposal exists and dispute window is currently active.
    DisputeUpheld,
}

/// Guardian action type emitted for audit trails.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardianActionKind {
    Void,
    CancelProposal,
    /// #344: a guardian ruling on a `SignersDisputable` dispute
    /// (`settle_dispute`). Appended last: unit variants encode by name, so the
    /// two earlier kinds keep their encoding. Never carried by
    /// [`GuardianAction`], which `settle_dispute` has never emitted.
    SettleDispute,
}

/// #344: who holds the resolver's guardian role. `Address` authenticates with
/// that address's `require_auth`; `Committee` names a committee of this
/// resolver's registry (`create_committee`), and an act needs an explicit
/// `signers` list of current members meeting its threshold, each signing.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuardianRef {
    Address(Address),
    Committee(u64),
}

/// #344: a proposed guardian handover, accepted by the new guardian itself.
/// Expires `ADMIN_PROPOSAL_TTL_SECS` after the proposal, like [`PendingAdmin`].
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingGuardian {
    pub guardian: GuardianRef,
    pub expires_at: u64,
}

/// #344: guardian acts on markets with `sets_minted >= threshold_sets` wait
/// `delay_secs` and can be vetoed by the threshold of committee
/// `committee_id`. `delay_secs` is bounded by [`MAX_GUARDIAN_DELAY`].
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VetoConfig {
    pub committee_id: u64,
    pub threshold_sets: i128,
    pub delay_secs: u64,
}

/// #344: a guardian act scheduled on a large market. `proposed_at` binds a
/// `CancelProposal` or `DisputeUpheld` void to the proposal it was decided
/// against (a different proposal at execution drops the act). The veto
/// committee and its epoch are pinned at scheduling, so a later rotation or
/// `set_veto_config` cannot change who may veto this act.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingGuardianAct {
    pub kind: GuardianActionKind,
    /// The reason (void, cancel) or verdict (settle) the act was decided with.
    pub detail: GuardianActDetail,
    pub proposed_at: Option<u64>,
    pub scheduled_at: u64,
    pub eta: u64,
    pub sets_minted: i128,
    pub veto_committee_id: u64,
    pub veto_epoch: u32,
    pub vetoes: u32,
}

/// #344: the argument a scheduled act carries: the `GuardianReason` of a void
/// or cancel, or the `Verdict` of a dispute settlement.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GuardianActDetail {
    Reason(GuardianReason),
    Verdict(Verdict),
}

impl GuardianActDetail {
    fn reason(self) -> Option<GuardianReason> {
        match self {
            Self::Reason(r) => Some(r),
            Self::Verdict(_) => None,
        }
    }

    fn verdict(self) -> Option<Verdict> {
        match self {
            Self::Verdict(v) => Some(v),
            Self::Reason(_) => None,
        }
    }
}

/// #344: one entry of [`Resolver::guardian_options_v2`]: a reason the
/// guardian may use now and whether using it is scheduled (`delayed`) rather
/// than immediate.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianOption {
    pub reason: GuardianReason,
    pub delayed: bool,
}

// The resolution-rule enum itself is **not** declared here any more: PR #176
// moved `ResolutionSpec` (and every config type it wraps) to
// `contracts/oracledesk-types`, re-exported at the top of this file. Router
// and treasury pass `resolver::ResolutionSpec` straight into
// `ResolutionSpecV2.rule`, so re-declaring a local superset enum here would
// break those crates — the enum's canonical home is the shared types crate,
// full stop. The decimal-scaled mode of issue #26 and the TWAP mode of issue
// #27 therefore commit through their own domain-tagged preimages,
// [`scaled_spec_hash`] and [`twap_spec_hash`], instead of through seventh and
// eighth `ResolutionSpec` variants; see ADR 0001 for the hash-space argument
// and the maintainer follow-up of moving the variants into the types crate
// (append-only) once that crate's toolchain gate is restored.

/// Domain tag prepended to a [`ResolutionSpecV2`] before hashing. Every legacy
/// preimage is the XDR of an `ScVal` and so starts with the bytes `00 00 00 10`
/// (`ScValType::Vec`), never with ASCII, which keeps the two hash spaces
/// disjoint. See `docs/adr/0004-spec-versioning.md`.
pub const SPEC_DOMAIN: &str = "oracledesk:resolution-spec";
const SPEC_V2_VERSION: u32 = 2;

/// Hash a legacy commitment is checked against: `sha256(XDR(rule))`.
pub fn legacy_spec_hash(env: &Env, rule: &ResolutionSpec) -> BytesN<32> {
    env.crypto().sha256(&rule.clone().to_xdr(env)).into()
}

/// Hash a V2 commitment is checked against: `sha256(SPEC_DOMAIN || XDR(spec))`.
pub fn spec_v2_hash(env: &Env, spec: &ResolutionSpecV2) -> BytesN<32> {
    let mut preimage = Bytes::from_slice(env, SPEC_DOMAIN.as_bytes());
    preimage.append(&spec.clone().to_xdr(env));
    env.crypto().sha256(&preimage).into()
}

/// Domain tag prepended to a [`ScaledPriceConfig`] before hashing (issue #26).
/// Same disjointness argument as [`SPEC_DOMAIN`]: every legacy preimage is an
/// `ScVal` XDR starting `00 00 00 10`, every V2 preimage starts with
/// `oracledesk:resolution-spec`, and this tag starts `oracledesk:scaled-` —
/// no preimage of one mode can be a preimage of another. Appending the tag
/// to the bare struct XDR (rather than wrapping it in a `ResolutionSpec`
/// variant) keeps `oracledesk-types` — the canonical, re-exported rule enum
/// every sibling contract flows through — untouched, and therefore every
/// already-committed `Price` / `Signers` / V2 `resolution_hash` byte-for-byte
/// unchanged. See `docs/adr/0001-resolution-commitment.md`.
pub const SCALED_SPEC_DOMAIN: &str = "oracledesk:scaled-price-spec";

/// Hash a decimal-scaled price commitment is checked against:
/// `sha256(SCALED_SPEC_DOMAIN || XDR(cfg))`. This is the preimage a market
/// commits to in `resolution_hash` for [`ScaledPriceConfig`] rules registered
/// through [`Resolver::register_scaled_price_spec`]; `scripts/spec-hash`
/// delegates to this same function so the tool cannot drift from the
/// contract.
pub fn scaled_spec_hash(env: &Env, cfg: &ScaledPriceConfig) -> BytesN<32> {
    let mut preimage = Bytes::from_slice(env, SCALED_SPEC_DOMAIN.as_bytes());
    preimage.append(&cfg.clone().to_xdr(env));
    env.crypto().sha256(&preimage).into()
}

/// Domain tag prepended to a [`TwapConfig`] before hashing (issue #27).
/// Same disjointness argument as [`SCALED_SPEC_DOMAIN`]: legacy preimages
/// start `00 00 00 10` (ScVal), V2 preimages start `oracledesk:resolution-`,
/// scaled preimages start `oracledesk:scaled-price-spec` and this tag starts
/// `oracledesk:price-twap-spec` — no preimage of one mode can be a preimage
/// of another. A TWAP market's `resolution_hash` therefore lives in its own
/// hash space and every already-committed `Price` / `Signers` / V2 hash
/// stays byte-for-byte valid (ADR 0001).
pub const TWAP_SPEC_DOMAIN: &str = "oracledesk:price-twap-spec";

/// Hash a TWAP commitment is checked against:
/// `sha256(TWAP_SPEC_DOMAIN || XDR(cfg))`, the [`TwapConfig`] counterpart
/// of [`scaled_spec_hash`]; `scripts/spec-hash` delegates to this same
/// function so the tool cannot drift from the contract.
pub fn twap_spec_hash(env: &Env, cfg: &TwapConfig) -> BytesN<32> {
    let mut preimage = Bytes::from_slice(env, TWAP_SPEC_DOMAIN.as_bytes());
    preimage.append(&cfg.clone().to_xdr(env));
    env.crypto().sha256(&preimage).into()
}

/// A proposed admin handover (#62). Absent when no transfer is pending.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAdmin {
    pub address: Address,
    pub expires_at: u64,
}

/// #149: a market's resolution bounty. The resolver holds it in the collateral
/// token until the market is finalized (paid to the finalizing caller) or
/// refunded to `funder`; `paid` records that one of those has happened.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BountyEscrow {
    pub amount: i128,
    pub funder: Address,
    pub paid: bool,
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    NotInitialized = 1,
    Unauthorized = 2,
    InvalidConfig = 3,
    MarketAlreadyConfigured = 4,
    MarketNotConfigured = 5,
    WrongMode = 6,
    MarketNotClosed = 7,
    PriceUnavailable = 8,
    StalePrice = 9,
    InvalidPrice = 10,
    NotSigner = 11,
    AlreadyAttested = 12,
    ThresholdNotReached = 13,
    DisputeActive = 14,
    DisputeWindowOpen = 15,
    NoProposal = 16,
    AlreadyFinalized = 17,
    SpecHashMismatch = 18,
    DeadlineNotReached = 19,
    ResolutionAvailable = 20,
    DomainMismatch = 21,
    StaleRound = 22,
    TooManySignatures = 23,
    DisputeWindowClosed = 24,
    NoDispute = 25,
    CommitteeNotFound = 26,
    RotationPending = 27,
    RotationNotReady = 28,
    RotationBoundExceeded = 29,
    DuplicateMember = 30,
    CommitteeTooLarge = 31,
    EvidenceDisabled = 32,
    EvidenceRequired = 33,
    EvidenceNotFound = 34,
    EvidenceAuthorMismatch = 35,
    EvidenceMarketMismatch = 36,
    EvidenceTooEarly = 37,
    EvidenceAlreadyUsed = 38,
    GuardianNotAllowed = 39,
    TooManyCancels = 40,
    SnapshotExists = 41,
    /// `accept_admin`/`cancel_admin_transfer` called with nothing proposed.
    NoPendingAdmin = 42,
    /// A proposed admin handover was not accepted within its `expires_at`.
    PendingAdminExpired = 43,
    /// #149: a bounty operation ran before `set_bounty_token`.
    BountyTokenNotSet = 44,
    /// #149: bounty amounts must be positive.
    InvalidBounty = 45,
    /// #149: bounties are funded only before the market's `close_time`.
    BountyFundingClosed = 46,
    /// #149: a market's escrow has one funder; any other address can neither
    /// top it up nor reclaim it.
    BountyFunderMismatch = 47,
    /// #149: no bounty was funded for this market.
    NoBounty = 48,
    /// #149: a bounty can be reclaimed only once the market is final.
    BountyNotFinal = 49,
    /// #344: `accept_guardian`/`cancel_guardian_transfer` with nothing proposed.
    NoPendingGuardian = 50,
    /// #344: a proposed guardian handover was not accepted in time.
    PendingGuardianExpired = 51,
    /// #344: the guardian is a committee, so the act needs the `_v2`
    /// entrypoint with an explicit `signers` list.
    GuardianSignersRequired = 52,
    /// #344: the `signers` list has fewer members than the committee threshold.
    GuardianThresholdNotMet = 53,
    /// #344: a guardian act is already scheduled for this market.
    GuardianActPending = 54,
    /// #344: no guardian act is scheduled for this market.
    NoGuardianAct = 55,
    /// #344: the scheduled act's `eta` has not been reached.
    GuardianActNotReady = 56,
    /// #344: `VetoConfig` out of bounds (delay 0 or above `MAX_GUARDIAN_DELAY`,
    /// negative threshold).
    InvalidVetoConfig = 57,
    // ── Cross-contract error range (ADR 0006, 1001..=1999) ──────────────────
    MarketCoreMarketNotFound      = 1044,
    MarketCoreNotFinal            = 1045,
    MarketCoreMarketNotOpen       = 1046,
    MarketCoreMarketClosed        = 1047,
    MarketCoreInsufficientLiquidity = 1048,
    MarketCoreInsufficientShares  = 1049,
    MarketCoreAlreadyClaimed      = 1050,
    MarketCoreNothingToRedeem     = 1051,
    MarketCoreInvalidAmount       = 1052,
    MarketCoreOverflow            = 1053,
    MarketCoreSlippageExceeded    = 1054,
    MarketCoreCallFailed          = 1055,
    RegistryCallFailed            = 1056,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    PendingAdmin,
    MarketCore,
    Price(u64),
    Signers(u64),
    /// Legacy (pre-`AttestedOutcome`) keys: never written any more, only read
    /// as a fallback and deleted on migration. See `ProposalV2`/`AttestationV2`/
    /// `CountV2` and `docs/adr/0003-attested-outcome-migration.md`.
    Proposal(u64),
    Attestation(u64, Outcome, Address),
    Count(u64, Outcome),
    State(u64),
    WeightedKeys(u64),
    /// Current attestation round of a weighted market (absent = 0).
    Round(u64),
    /// Outcome a key signed in a round; one signature per key per round.
    SigSeen(u64, u32, BytesN<32>),
    /// Accumulated signer weight for (market, round, outcome).
    Weight(u64, u32, Outcome),
    Disputable(u64),
    Dispute(u64),
    EscalationVote(u64, Address),
    EscalationCount(u64, Verdict),
    NextCommitteeId,
    Committee(u64),
    Rotation(u64),
    CommitteeSpec(u64),
    MemberAt(u64, u32),
    AttestEpoch(u64, Address),
    Hybrid(u64),
    EvidenceConfig,
    EvidencePolicy(u64),
    EvidenceUsed(u64),
    EvidenceCount(u64),
    Evidence(u64, u32),
    Cancels(u64),
    /// Versioned rather than reusing `Attestation`/`Count`/`Proposal` with a
    /// new payload type: explicit V2 keys keep the migration auditable and do
    /// not depend on the two outcome enums happening to share an encoding.
    AttestationV2(u64, AttestedOutcome, Address),
    CountV2(u64, AttestedOutcome),
    ProposalV2(u64),
    Snapshot(u64),
    /// Appended last: union discriminants are positional, so earlier keys
    /// keep their encoding and live markets' stored data still decodes.
    /// A new key (not `Price` under a wrapper enum) because values already
    /// stored under `DataKey::Price` are bare `PriceConfig` XDR and must not
    /// be reinterpreted (issue #26).
    PriceScaled(u64),
    /// Appended last (after `PriceScaled`, same positional-discriminant
    /// discipline, issue #27): a revealed TWAP rule's `TwapConfig` lives
    /// under its own key so no stored payload is ever reinterpreted.
    PriceTwap(u64),
    /// #297: timestamp at which an epoch of a committee started. Written in
    /// `create_committee` (epoch 1) and `execute_rotation` (new epoch). Used
    /// by `epoch_at` to walk back from the current epoch to the one in force
    /// at a market's close_time.
    EpochStart(u64, u32),
    /// #297: the pinned (committee_id, epoch) for a committee market, set on
    /// the first attestation after close or through `pin_committee_epoch`.
    /// Absent until pinned, so pre-attestation views compute the would-be pin
    /// without writing.
    MarketEpoch(u64),
    /// #314: extended hybrid spec with richer fallback authority.
    /// Appended last to preserve existing discriminant positions.
    HybridV2(u64),
    /// #149: collateral token the bounty escrow holds (instance storage).
    /// Appended last to preserve existing discriminant positions.
    BountyToken,
    /// #149: a market's bounty escrow (persistent storage). Appended last.
    Bounty(u64),
    /// #326: outcome a weighted key signed in a round through the v2 message
    /// (value: `AttestedOutcome`). Together with the legacy `SigSeen` this
    /// enforces one signature per key per round across both versions.
    SigSeenV2(u64, u32, BytesN<32>),
    /// #326: weight accumulated by v2 signatures for (market, round, outcome).
    /// v1 keeps writing `Weight`; the two are summed, never double-written.
    WeightV2(u64, u32, AttestedOutcome),
    /// #326: instance flag. Once set by the admin, v1 `submit_signatures`
    /// returns `WrongMode`. One-way: there is no entrypoint to clear it.
    AttestV1Disabled,
    /// #321: the TWAP grid period (`resolution()`) pinned for a market at
    /// reveal, or at its first sample snapshot for markets revealed before
    /// the pin existed, so a later feed change cannot move the slots.
    TwapGrid(u64),
    /// #321: stored TWAP grid samples, `Map<slot_ts, TwapSlot>`, at most
    /// `MAX_TWAP_SAMPLES` entries in one ledger entry.
    TwapSamples(u64),
    /// #321: the grid record and feed decimals pinned for a scaled market.
    ScaledSnapshot(u64),
    /// #344: the guardian role (`GuardianRef`, instance storage). Absent only
    /// on a resolver upgraded in place from before #344, where the admin
    /// remains the guardian until `accept_guardian` sets it.
    Guardian,
    /// #344: a proposed guardian handover (`PendingGuardian`, instance).
    PendingGuardian,
    /// #344: the veto configuration for large markets (`VetoConfig`, instance).
    VetoConfig,
    /// #344: the guardian snapshotted for a market at reveal (persistent).
    MarketGuardian(u64),
    /// #344: a guardian act scheduled on a market (`PendingGuardianAct`).
    PendingGuardianAct(u64),
    /// #344: a veto committee member's vote against a market's pending act.
    /// Removed together with the act, so a later act starts from zero.
    GuardianVeto(u64, Address),
}

/// #297: A committee member set snapshotted at a specific epoch. Loaded from
/// `MemberAt(committee_id, epoch)` so attestations and quorum always use the
/// epoch that was in force at the market's close_time, not the live committee.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitteeSnapshot {
    pub epoch: u32,
    pub members: Vec<Address>,
    pub threshold: u32,
}

/// #344: what a scheduled guardian act was decided against: the time it was
/// scheduled (inside the dispute window for window-bound acts) and the
/// proposal it targeted.
struct ActBound {
    scheduled_at: u64,
    proposed_at: Option<u64>,
}

/// The registered signer group/authority, whichever kind the market committed to.
/// Gives `finalize_signers` and `expire_market` one view of "dispute window"
/// and "does this outcome have quorum".
enum SignerAuthority {
    Signers(SignerConfig),
    Weighted(WeightedKeyConfig),
    Disputable(DisputableSignerConfig),
    /// #297: the second field is the pinned epoch snapshot, loaded from
    /// `MemberAt(committee_id, pinned_epoch)`. If the market is not yet pinned
    /// (no attestation has happened and `pin_committee_epoch` has not run),
    /// the snapshot is computed from the would-be pin without writing.
    Committee(CommitteeRef, CommitteeSnapshot),
    Hybrid(HybridConfig),
    /// #314: extended hybrid with richer fallback authority.
    HybridV2(HybridConfigV2, Option<CommitteeSnapshot>),
}

impl SignerAuthority {
    fn dispute_window(&self) -> u64 {
        match self {
            Self::Signers(cfg) => cfg.dispute_window,
            Self::Weighted(cfg) => cfg.dispute_window,
            Self::Disputable(cfg) => cfg.dispute_window,
            Self::Committee(r, _) => r.dispute_window,
            Self::Hybrid(cfg) => cfg.fallback.dispute_window,
            Self::HybridV2(cfg, _) => match &cfg.fallback {
                FallbackAuthority::Signers(s) => s.dispute_window,
                FallbackAuthority::Committee(r) => r.dispute_window,
                FallbackAuthority::WeightedKeys(w) => w.dispute_window,
            },
        }
    }
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceResolution {
    #[topic]
    pub market_id: u64,
    pub price: i128,
    pub price_timestamp: u64,
    pub outcome: Outcome,
}

/// `PriceResolution` plus whether the price came from a stored
/// [`PriceSnapshot`]. Both are emitted for one release so indexers decoding
/// `PriceResolution` keep working while they move to this event.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceResolutionV2 {
    #[topic]
    pub market_id: u64,
    pub price: i128,
    pub price_timestamp: u64,
    pub outcome: Outcome,
    pub from_snapshot: bool,
}

/// Emitted alongside the unchanged [`PriceResolution`]/[`PriceResolutionV2`]
/// for a [`ScaledPriceConfig`] settlement (issue #26): the raw feed price,
/// the feed's `decimals()`, the threshold rescaled to the comparison scale,
/// and the grid-aligned lookup timestamp. New event type, so existing
/// indexer decoders are untouched.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceResolutionScaled {
    #[topic]
    pub market_id: u64,
    pub raw_price: i128,
    pub feed_decimals: u32,
    pub threshold_scaled: i128,
    pub lookup_timestamp: u64,
    pub outcome: Outcome,
}

/// Emitted alongside the [`PriceResolution`]/[`PriceResolutionV2`] pair for
/// a [`TwapConfig`] settlement (issue #27): the floored time-weighted
/// average, how many grid records answered, and the oldest/newest sample
/// timestamps. New event type, so existing indexer decoders are untouched.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TwapResolution {
    #[topic]
    pub market_id: u64,
    pub twap: i128,
    pub samples: u32,
    pub first_ts: u64,
    pub last_ts: u64,
    pub outcome: Outcome,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceSnapshotted {
    #[topic]
    pub market_id: u64,
    pub price: i128,
    pub price_timestamp: u64,
    pub taken_by: Address,
}

/// No longer emitted (superseded by [`ResolutionFinalizedV2`]); kept in the
/// contract spec so clients can still decode historical events.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolutionFinalized {
    #[topic]
    pub market_id: u64,
    pub outcome: Outcome,
    pub finalized_at: u64,
}

/// No longer emitted (superseded by [`ResolutionProposedV2`]); kept in the
/// contract spec so clients can still decode historical events.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolutionProposed {
    #[topic]
    pub market_id: u64,
    pub outcome: Outcome,
    pub proposed_at: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolutionFinalizedV2 {
    #[topic]
    pub market_id: u64,
    pub outcome: AttestedOutcome,
    pub finalized_at: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolutionProposedV2 {
    #[topic]
    pub market_id: u64,
    pub outcome: AttestedOutcome,
    pub proposed_at: u64,
}

/// #321: `snapshot_twap_samples` stored `stored` new slots; `total` slots of
/// the market's grid are now stored.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TwapSamplesSnapshotted {
    #[topic]
    pub market_id: u64,
    pub stored: u32,
    pub total: u32,
    pub taken_by: Address,
}

/// #321: where a scaled or TWAP resolution got its feed data. Emitted next to
/// the unchanged `PriceResolutionScaled` / `TwapResolution` events.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceResolutionSource {
    #[topic]
    pub market_id: u64,
    pub from_snapshot: bool,
    pub stored_slots: u32,
    pub live_slots: u32,
}

/// #326: a batch of weighted-key signatures added weight to `outcome` in
/// `round`. `version` is the signed-message version (1 or 2).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignaturesSubmitted {
    #[topic]
    pub market_id: u64,
    pub round: u32,
    pub outcome: AttestedOutcome,
    pub added_weight: u32,
    pub version: u32,
}

/// A signer committee finalized an `Invalid` proposal and voided the market.
/// Distinguishes committee voids from `GuardianAction { action: Void }`.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitteeVoided {
    #[topic]
    pub market_id: u64,
    pub finalized_at: u64,
    pub invalid_count: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Disputed {
    #[topic]
    pub market_id: u64,
    pub disputer: Address,
    pub bond: i128,
    /// What the disputer claims is correct; `None` claims the market is invalid.
    pub alternative: Option<Outcome>,
}

/// `disputer_won` is true when the bond returns to the disputer because the
/// ruling overturned the proposal. A timeout (`expire_dispute`) also refunds
/// the bond but is reported as `verdict: Invalid, disputer_won: false`. That
/// pair also describes a ruling of `Invalid` that upholds an `Invalid`
/// proposal; the two differ in the bond's payee (disputer on timeout,
/// market-core treasury when upheld), readable from the `Dispute` entry
/// until `claim_dispute_bond` runs. `payout` is the escrowed bond, claimable
/// by its payee.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeSettled {
    #[topic]
    pub market_id: u64,
    pub verdict: Verdict,
    pub disputer_won: bool,
    pub payout: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketExpired {
    #[topic]
    pub market_id: u64,
    pub close_time: u64,
    pub deadline: u64,
    pub mode: ExpiryMode,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitteeCreated {
    #[topic]
    pub committee_id: u64,
    pub admin: Address,
    pub threshold: u32,
    pub members: Vec<Address>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RotationProposed {
    #[topic]
    pub committee_id: u64,
    pub executable_at: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RotationExecuted {
    #[topic]
    pub committee_id: u64,
    pub epoch: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RotationCancelled {
    #[topic]
    pub committee_id: u64,
}

/// #297: Emitted when a committee market's epoch is pinned to the epoch in
/// force at close_time, either through the first attestation or through
/// `pin_committee_epoch`.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitteeEpochPinned {
    #[topic]
    pub market_id: u64,
    pub committee_id: u64,
    pub epoch: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FallbackOpened {
    #[topic]
    pub market_id: u64,
    pub opened_at: u64,
    pub last_error: u32,
}

/// `proposal_outcome` (like `Attested::outcome`) was a market-core `Outcome`;
/// `Yes`/`No` encode identically, so only `Invalid` is new to decoders.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FallbackSuperseded {
    #[topic]
    pub market_id: u64,
    pub proposal_outcome: AttestedOutcome,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attested {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub signer: Address,
    pub outcome: AttestedOutcome,
    pub trace_id: Option<u64>,
    pub count: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianAction {
    #[topic]
    pub market_id: u64,
    pub action: GuardianActionKind,
    pub reason: GuardianReason,
    pub at: u64,
}

/// #344: a guardian handover was proposed by the admin.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianTransferProposed {
    pub new_guardian: GuardianRef,
    pub expires_at: u64,
}

/// #344: the guardian role changed (`accept_guardian`).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianChanged {
    pub old: GuardianRef,
    pub new: GuardianRef,
}

/// #344: a pending guardian handover was withdrawn by the admin.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianTransferCancelled {}

/// #344: the admin set or cleared the veto configuration.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VetoConfigSet {
    pub config: Option<VetoConfig>,
}

/// #344: a guardian act on a large market was scheduled instead of executed.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianActScheduled {
    #[topic]
    pub market_id: u64,
    pub kind: GuardianActionKind,
    pub reason: Option<GuardianReason>,
    pub verdict: Option<Verdict>,
    pub eta: u64,
    pub sets_minted: i128,
}

/// #344: one veto committee member voted against a pending act.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianVetoCast {
    #[topic]
    pub market_id: u64,
    pub member: Address,
    pub vetoes: u32,
}

/// #344: the veto committee reached its threshold; the pending act is gone.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianActVetoed {
    #[topic]
    pub market_id: u64,
    pub kind: GuardianActionKind,
    pub vetoes: u32,
}

/// #344: a scheduled guardian act was performed by `execute_guardian_act`.
/// Void and cancel acts also emit the legacy [`GuardianAction`].
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianActExecuted {
    #[topic]
    pub market_id: u64,
    pub kind: GuardianActionKind,
    pub reason: Option<GuardianReason>,
    pub verdict: Option<Verdict>,
    pub sets_minted: i128,
    pub at: u64,
}

/// #344: a scheduled act whose precondition no longer held at execution (the
/// feed recovered, the proposal changed, the market finalized) was removed
/// without effect.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuardianActDropped {
    #[topic]
    pub market_id: u64,
    pub kind: GuardianActionKind,
    pub reason: Option<GuardianReason>,
    pub at: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminTransferProposed {
    pub new_admin: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminTransferred {
    pub old: Address,
    pub new: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminTransferCancelled {}

/// #149: a market's bounty was escrowed (`total` is the escrow after top-up).
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BountyFunded {
    #[topic]
    pub market_id: u64,
    pub funder: Address,
    pub amount: i128,
    pub total: i128,
}

/// #149: a market's bounty was paid to the caller that finalized it.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BountyPaid {
    #[topic]
    pub market_id: u64,
    pub caller: Address,
    pub amount: i128,
}

/// #149: an unpaid bounty went back to its funder.
#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BountyRefunded {
    #[topic]
    pub market_id: u64,
    pub funder: Address,
    pub amount: i128,
}

/// SEP-40 Oracle Consumer interface, as implemented by Reflector feeds.
/// `decimals` and `resolution` are the feed's fixed-point scale and record
/// grid; `price` returns a record only for a timestamp exactly on one
/// (`Option<PriceData>` for a gap or an aged-out query); `lastprice` is the
/// newest stored observation, used by [`Resolver::preview_price`] for feed
/// health checks only, never for resolution.
#[soroban_sdk::contractclient(name = "ReflectorPriceClient")]
pub trait ReflectorPrice {
    fn decimals(env: Env) -> u32;
    fn resolution(env: Env) -> u32;
    fn price(env: Env, asset: OracleAsset, timestamp: u64) -> Option<PriceData>;
    fn lastprice(env: Env, asset: OracleAsset) -> Option<PriceData>;
}

#[contract]
pub struct Resolver;

#[soroban_sdk::contractclient(name = "MarketCoreWiringClient")]
pub trait MarketCoreWiring {
    fn accept_resolver(env: Env) -> Result<(), soroban_sdk::Error>;
}

#[contractimpl]
impl Resolver {
    /// `guardian` (#344) holds the guardian role (`cancel_proposal`,
    /// `guardian_void_market`, `settle_dispute`), separate from `admin`. It
    /// may be the same address; it changes only through `propose_guardian` /
    /// `accept_guardian`.
    pub fn __constructor(env: Env, admin: Address, market_core: Address, guardian: Address) {
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage()
            .instance()
            .set(&DataKey::MarketCore, &market_core);
        env.storage()
            .instance()
            .set(&DataKey::Guardian, &GuardianRef::Address(guardian));
    }

    pub fn market_core(env: Env) -> Address {
        env.storage().instance().get(&DataKey::MarketCore).unwrap()
    }

    pub fn rule_kind(env: Env, market_id: u64) -> Option<RuleKind> {
        let storage = env.storage().persistent();
        if storage.has(&DataKey::Price(market_id)) {
            Some(RuleKind::Price)
        } else if storage.has(&DataKey::Signers(market_id)) {
            Some(RuleKind::Signers)
        } else if storage.has(&DataKey::WeightedKeys(market_id)) {
            Some(RuleKind::WeightedKeys)
        } else if storage.has(&DataKey::Disputable(market_id)) {
            Some(RuleKind::SignersDisputable)
        } else if storage.has(&DataKey::CommitteeSpec(market_id)) {
            Some(RuleKind::Committee)
        } else if storage.has(&DataKey::Hybrid(market_id)) {
            Some(RuleKind::Hybrid)
        } else if storage.has(&DataKey::PriceScaled(market_id)) {
            Some(RuleKind::ScaledPrice)
        } else if storage.has(&DataKey::PriceTwap(market_id)) {
            Some(RuleKind::Twap)
        } else {
            None
        }
    }

    pub fn admin(env: Env) -> Result<Address, Error> {
        Self::instance_get(&env, DataKey::Admin)
    }

    /// The pending admin proposal, including its expiry, if one exists.
    pub fn pending_admin(env: Env) -> Option<PendingAdmin> {
        Self::load_pending(&env)
    }

    pub fn accept_market_core_role(env: Env) {
        let core = Self::market_core(env.clone());
        MarketCoreWiringClient::new(&env, &core).accept_resolver();
    }

    /// Consent to migrate one market from this resolver to a newly wired resolver.
    /// The market-core migration only succeeds while this resolver's address
    /// authorizes the market-core call, so this entrypoint provides governance
    /// acknowledgement from the resolver admin.
    pub fn consent_resolver_migration(
        env: Env,
        _market_id: u64,
        _new_resolver: Address,
    ) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.current_contract_address().require_auth();
        Ok(())
    }

    // ----- admin ----------------------------------------------------------

    /// Starts a two-step handover of the admin role. The new admin must call
    /// `accept_admin` itself, so a typo cannot hand control to an address
    /// nobody holds.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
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
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
        let old: Address = Self::instance_get(&env, DataKey::Admin)?;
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
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
        env.storage().instance().remove(&DataKey::PendingAdmin);
        AdminTransferCancelled {}.publish(&env);
        Ok(())
    }

    // ----- guardian role (#344) -------------------------------------------

    /// The global guardian new reveals snapshot. On a resolver upgraded from
    /// before #344 (no `Guardian` entry yet) this is the admin as an address.
    pub fn guardian(env: Env) -> Result<GuardianRef, Error> {
        if let Some(g) = Self::stored_guardian(&env) {
            return Ok(g);
        }
        Ok(GuardianRef::Address(Self::instance_get(
            &env,
            DataKey::Admin,
        )?))
    }

    /// The pending guardian handover, including its expiry, if one exists.
    pub fn pending_guardian(env: Env) -> Option<PendingGuardian> {
        env.storage().instance().get(&DataKey::PendingGuardian)
    }

    /// The guardian that may act on `market_id`: the guardian snapshotted at
    /// reveal, else (unrevealed markets, and markets revealed before #344)
    /// the global guardian, else the admin.
    pub fn market_guardian(env: Env, market_id: u64) -> Result<GuardianRef, Error> {
        Self::effective_guardian(&env, market_id)
    }

    /// Starts a two-step guardian handover. Admin only; the new guardian must
    /// accept itself (`accept_guardian`) within `ADMIN_PROPOSAL_TTL_SECS`. A
    /// committee guardian must exist in this resolver's registry.
    pub fn propose_guardian(env: Env, new_guardian: GuardianRef) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if let GuardianRef::Committee(id) = &new_guardian {
            Self::load_committee(&env, *id)?;
        }
        let expires_at = env.ledger().timestamp() + ADMIN_PROPOSAL_TTL_SECS;
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
        env.storage().instance().set(
            &DataKey::PendingGuardian,
            &PendingGuardian {
                guardian: new_guardian.clone(),
                expires_at,
            },
        );
        GuardianTransferProposed {
            new_guardian,
            expires_at,
        }
        .publish(&env);
        Ok(())
    }

    /// Completes a guardian handover. The proposed guardian authenticates:
    /// an address signs; a committee passes `signers` (current members, at
    /// least its threshold, each signing). `signers` is ignored for an
    /// address. Once this runs, the admin no longer acts as guardian for any
    /// market that did not snapshot it.
    pub fn accept_guardian(env: Env, signers: Vec<Address>) -> Result<(), Error> {
        let pending: PendingGuardian = env
            .storage()
            .instance()
            .get(&DataKey::PendingGuardian)
            .ok_or(Error::NoPendingGuardian)?;
        if env.ledger().timestamp() > pending.expires_at {
            return Err(Error::PendingGuardianExpired);
        }
        Self::authenticate_guardian(&env, &pending.guardian, Some(&signers))?;
        let old = Self::guardian(env.clone())?;
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
        let s = env.storage().instance();
        s.set(&DataKey::Guardian, &pending.guardian);
        s.remove(&DataKey::PendingGuardian);
        GuardianChanged {
            old,
            new: pending.guardian,
        }
        .publish(&env);
        Ok(())
    }

    /// Withdraws a pending guardian handover (admin only).
    pub fn cancel_guardian_transfer(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if !env.storage().instance().has(&DataKey::PendingGuardian) {
            return Err(Error::NoPendingGuardian);
        }
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
        env.storage().instance().remove(&DataKey::PendingGuardian);
        GuardianTransferCancelled {}.publish(&env);
        Ok(())
    }

    /// Sets (`Some`) or clears (`None`) the veto configuration. Admin only and
    /// meant to run through the timelock (ADR 0008). It applies to acts
    /// scheduled afterwards: a pending act keeps its `eta`, veto committee
    /// and epoch, so no change can speed up or un-veto an act in flight.
    pub fn set_veto_config(env: Env, config: Option<VetoConfig>) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let s = env.storage().instance();
        match &config {
            Some(cfg) => {
                if cfg.delay_secs == 0
                    || cfg.delay_secs > MAX_GUARDIAN_DELAY
                    || cfg.threshold_sets < 0
                {
                    return Err(Error::InvalidVetoConfig);
                }
                Self::load_committee(&env, cfg.committee_id)?;
                s.set(&DataKey::VetoConfig, cfg);
            }
            None => s.remove(&DataKey::VetoConfig),
        }
        env.storage().instance().extend_ttl(BUMP_THRESHOLD, BUMP_TO);
        VetoConfigSet { config }.publish(&env);
        Ok(())
    }

    pub fn veto_config(env: Env) -> Option<VetoConfig> {
        Self::veto_config_internal(&env)
    }

    /// The guardian act scheduled on `market_id`, if any.
    pub fn pending_guardian_act(env: Env, market_id: u64) -> Option<PendingGuardianAct> {
        env.storage()
            .persistent()
            .get(&DataKey::PendingGuardianAct(market_id))
    }

    /// Permissionless once `eta` has passed: re-checks the act's precondition
    /// (the feed may have recovered, the proposal may have changed, the
    /// market may be final) and performs it. Returns `true` if the act ran and
    /// `false` if its precondition no longer held, in which case the act is
    /// removed without effect (`GuardianActDropped`). Either way the act no
    /// longer freezes the market.
    pub fn execute_guardian_act(env: Env, market_id: u64) -> Result<bool, Error> {
        let act: PendingGuardianAct = env
            .storage()
            .persistent()
            .get(&DataKey::PendingGuardianAct(market_id))
            .ok_or(Error::NoGuardianAct)?;
        let now = env.ledger().timestamp();
        if now < act.eta {
            return Err(Error::GuardianActNotReady);
        }
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        Self::clear_guardian_act(&env, market_id, &act);
        let bound = ActBound {
            scheduled_at: act.scheduled_at,
            proposed_at: act.proposed_at,
        };
        let ready = match act.kind {
            GuardianActionKind::Void => match act.detail.reason() {
                Some(reason) => {
                    Self::check_void(&env, market_id, &market, reason, now, Some(&bound)).is_ok()
                }
                None => false,
            },
            GuardianActionKind::CancelProposal => {
                Self::check_cancel(&env, market_id, now, Some(&bound)).is_ok()
            }
            GuardianActionKind::SettleDispute => Self::check_settle(&env, market_id).is_ok(),
        };
        if !ready {
            GuardianActDropped {
                market_id,
                kind: act.kind,
                reason: act.detail.reason(),
                at: now,
            }
            .publish(&env);
            return Ok(false);
        }
        match act.kind {
            GuardianActionKind::Void => {
                let reason = act.detail.reason().ok_or(Error::GuardianNotAllowed)?;
                Self::do_void(&env, market_id, &market, reason, now)?;
            }
            GuardianActionKind::CancelProposal => {
                Self::do_cancel(&env, market_id, market.close_time, now)?;
            }
            GuardianActionKind::SettleDispute => {
                let verdict = act.detail.verdict().ok_or(Error::GuardianNotAllowed)?;
                Self::apply_verdict(&env, market_id, verdict)?;
            }
        }
        GuardianActExecuted {
            market_id,
            kind: act.kind,
            reason: act.detail.reason(),
            verdict: act.detail.verdict(),
            sets_minted: market.sets_minted,
            at: now,
        }
        .publish(&env);
        Ok(true)
    }

    /// A member of the pending act's veto committee (as of the epoch pinned
    /// at scheduling) votes against it. At the committee's threshold the act
    /// is deleted (`GuardianActVetoed`). Allowed until the act is executed.
    pub fn veto_guardian_act(env: Env, market_id: u64, member: Address) -> Result<(), Error> {
        member.require_auth();
        let key = DataKey::PendingGuardianAct(market_id);
        let mut act: PendingGuardianAct = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::NoGuardianAct)?;
        let snapshot = Self::load_snapshot(&env, act.veto_committee_id, act.veto_epoch)?;
        if !Self::contains(&snapshot.members, &member) {
            return Err(Error::NotSigner);
        }
        let vote = DataKey::GuardianVeto(market_id, member.clone());
        if env.storage().persistent().has(&vote) {
            return Err(Error::AlreadyAttested);
        }
        act.vetoes += 1;
        GuardianVetoCast {
            market_id,
            member,
            vetoes: act.vetoes,
        }
        .publish(&env);
        if act.vetoes >= snapshot.threshold {
            Self::clear_guardian_act(&env, market_id, &act);
            GuardianActVetoed {
                market_id,
                kind: act.kind,
                vetoes: act.vetoes,
            }
            .publish(&env);
            return Ok(());
        }
        let close_time = Self::market_close_time(&env, market_id)?;
        Self::persist_market(&env, &vote, &true, close_time);
        Self::persist_market(&env, &key, &act, close_time);
        Ok(())
    }

    /// Reveals the resolution rule committed to at market creation. Anyone
    /// may call this (there is no admin gate) because the only thing that
    /// makes a spec acceptable is that it hashes to `market.resolution_hash`
    /// — the commitment, not the caller, is the authority. Fails if a spec
    /// was already registered for this market.
    pub fn register_price_spec(env: Env, market_id: u64, spec: PriceConfig) -> Result<(), Error> {
        let rule = ResolutionSpec::Price(spec);
        Self::reveal(&env, market_id, &rule, &legacy_spec_hash(&env, &rule))
    }

    /// Reveals a decimal-explicit price rule committed to as
    /// `sha256(SCALED_SPEC_DOMAIN || XDR(ScaledPriceConfig))` (issue #26).
    /// Same commit/reveal flow as [`register_price_spec`];
    /// `threshold_decimals` above [`MAX_THRESHOLD_DECIMALS`] is
    /// `InvalidConfig` (no `i128` scale factor exists that large). The
    /// preimage is its own domain-tagged space rather than a
    /// `ResolutionSpec` variant because PR #176 moved that enum to
    /// `oracledesk-types` (edited only via maintainer follow-up; see ADR
    /// 0001) — every existing `Price` / `Signers` / V2 commitment stays
    /// byte-for-byte valid either way.
    pub fn register_scaled_price_spec(
        env: Env,
        market_id: u64,
        spec: ScaledPriceConfig,
    ) -> Result<(), Error> {
        Self::assert_unconfigured(&env, market_id)?;
        Self::validate_scaled_rule(&spec)?;
        let close_time = Self::assert_matches_commitment(&env, market_id, &scaled_spec_hash(&env, &spec))?;
        Self::store_scaled_rule(&env, market_id, &spec, close_time);
        Self::bump_market_entries(&env, market_id, close_time);
        Ok(())
    }

    /// Reveals a time-weighted-average price rule committed to as
    /// `sha256(TWAP_SPEC_DOMAIN || XDR(TwapConfig))` (issue #27). Same
    /// commit/reveal flow as [`register_scaled_price_spec`], with two
    /// differences. First, the static validation
    /// ([`validate_twap_rule`]): `window > 0`, `min_samples >= 2`,
    /// `max_gap` in `(0, window]`, `threshold >= 0`. Second, feasibility is
    /// checked *against the live feed*: the grid period only exists
    /// on-chain, so registration calls `resolution()` on the configured
    /// reflector and rejects `window / resolution > MAX_TWAP_SAMPLES` or
    /// `min_samples > window / resolution` with `InvalidConfig`. This makes
    /// the reflector required reachable at registration (a trapping feed
    /// gives `PriceUnavailable`) — deliberate: an unresolvable TWAP market
    /// is caught at reveal time, not at close.
    pub fn register_twap_spec(env: Env, market_id: u64, spec: TwapConfig) -> Result<(), Error> {
        Self::assert_unconfigured(&env, market_id)?;
        let resolution = Self::validate_twap_rule(&env, &spec)?;
        let close_time = Self::assert_matches_commitment(&env, market_id, &twap_spec_hash(&env, &spec))?;
        Self::store_twap_rule(&env, market_id, &spec, close_time);
        // #321: pin the grid read for the feasibility check, so a later
        // `resolution()` change cannot move which slots count.
        Self::persist_market(&env, &DataKey::TwapGrid(market_id), &resolution, close_time);
        Self::bump_market_entries(&env, market_id, close_time);
        Ok(())
    }

    /// See `register_price_spec` — same commit/reveal rule, signer mode.
    pub fn register_signer_spec(env: Env, market_id: u64, spec: SignerConfig) -> Result<(), Error> {
        let rule = ResolutionSpec::Signers(spec);
        Self::reveal(&env, market_id, &rule, &legacy_spec_hash(&env, &rule))
    }

    /// See `register_price_spec` — same commit/reveal rule, signer mode whose
    /// proposals can be challenged with a bond (see `dispute`).
    pub fn register_disputable_spec(
        env: Env,
        market_id: u64,
        spec: DisputableSignerConfig,
    ) -> Result<(), Error> {
        let rule = ResolutionSpec::SignersDisputable(spec);
        Self::reveal(&env, market_id, &rule, &legacy_spec_hash(&env, &rule))
    }

    /// See `register_price_spec` — same commit/reveal rule, weighted Ed25519
    /// committee that signs off-chain and is verified by `submit_signatures`.
    pub fn register_weighted_key_spec(
        env: Env,
        market_id: u64,
        spec: WeightedKeyConfig,
    ) -> Result<(), Error> {
        let rule = ResolutionSpec::WeightedKeys(spec);
        Self::reveal(&env, market_id, &rule, &legacy_spec_hash(&env, &rule))
    }

    /// Reveals a rule committed to through a [`ResolutionSpecV2`] envelope.
    /// The envelope must name this network and this resolver's market-core
    /// (`DomainMismatch`), use a non-zero salt and the current `version`
    /// (`InvalidConfig`), and hash to the market's commitment
    /// (`SpecHashMismatch`). The inner rule is then validated and stored
    /// exactly as the legacy entrypoints do.
    pub fn register_spec_v2(env: Env, market_id: u64, spec: ResolutionSpecV2) -> Result<(), Error> {
        if spec.version != SPEC_V2_VERSION || spec.salt == BytesN::from_array(&env, &[0; 32]) {
            return Err(Error::InvalidConfig);
        }
        if spec.network_id != env.ledger().network_id()
            || spec.market_core != Self::instance_get::<Address>(&env, DataKey::MarketCore)?
        {
            return Err(Error::DomainMismatch);
        }
        Self::reveal(&env, market_id, &spec.rule, &spec_v2_hash(&env, &spec))
    }

    /// Registers a reusable committee specification for `market_id`.
    pub fn register_committee_spec(
        env: Env,
        market_id: u64,
        spec: CommitteeRef,
    ) -> Result<(), Error> {
        Self::assert_unconfigured(&env, market_id)?;
        Self::validate_committee_ref(&env, &spec)?;
        let rule = ResolutionSpec::Committee(spec);
        let close_time = Self::assert_matches_commitment(&env, market_id, &legacy_spec_hash(&env, &rule))?;
        Self::store_rule(&env, market_id, &rule, close_time);
        Ok(())
    }

    /// Registers a hybrid resolution specification (price feed with attested fallback).
    pub fn register_hybrid_spec(env: Env, market_id: u64, spec: HybridConfig) -> Result<(), Error> {
        let rule = ResolutionSpec::Hybrid(spec);
        Self::reveal(&env, market_id, &rule, &legacy_spec_hash(&env, &rule))
    }

    /// Registers a hybrid V2 resolution specification (price feed with richer fallback).
    ///
    /// Unlike `register_hybrid_spec`, the fallback can be a committee or a
    /// weighted-key group, not only bare signers (issue #314).
    pub fn register_hybrid_v2_spec(
        env: Env,
        market_id: u64,
        spec: HybridConfigV2,
    ) -> Result<(), Error> {
        Self::validate_hybrid_v2(&env, &spec)?;
        let rule = ResolutionSpec::HybridV2(spec);
        Self::reveal(&env, market_id, &rule, &legacy_spec_hash(&env, &rule))
    }

    /// Creates a reusable committee with an admin, member set, threshold, and time-lock delay.
    /// The named `admin` must authorise creation (#304): without this gate anyone could
    /// create a committee claiming any address as its admin, consuming sequential ids and
    /// filling instance storage at zero cost beyond fees.
    pub fn create_committee(
        env: Env,
        admin: Address,
        members: Vec<Address>,
        threshold: u32,
        rotation_delay: u64,
    ) -> Result<u64, Error> {
        // #304: require the named admin's auth before allocating a committee id.
        admin.require_auth();
        Self::validate_committee_members(&members)?;
        if threshold == 0 || threshold > members.len() {
            return Err(Error::InvalidConfig);
        }
        if rotation_delay < MIN_ROTATION_DELAY {
            return Err(Error::InvalidConfig);
        }
        let id_key = DataKey::NextCommitteeId;
        let id: u64 = env.storage().instance().get(&id_key).unwrap_or(0);
        env.storage().instance().set(&id_key, &(id + 1));

        let committee = Committee {
            admin: admin.clone(),
            members: members.clone(),
            threshold,
            epoch: 1,
            rotation_delay,
        };
        let comm_key = DataKey::Committee(id);
        Self::persist(&env, &comm_key, &committee);

        let snap_key = DataKey::MemberAt(id, 1);
        Self::persist(&env, &snap_key, &(members.clone(), threshold));

        // #297: record the timestamp at which epoch 1 started.
        let epoch_start_key = DataKey::EpochStart(id, 1);
        Self::persist(&env, &epoch_start_key, &env.ledger().timestamp());

        CommitteeCreated {
            committee_id: id,
            admin,
            threshold,
            members,
        }
        .publish(&env);
        Ok(id)
    }

    /// Proposes a new member set and threshold for a committee, executable after rotation_delay.
    pub fn propose_rotation(
        env: Env,
        committee_id: u64,
        members: Vec<Address>,
        threshold: u32,
    ) -> Result<u64, Error> {
        let committee: Committee = Self::load_committee(&env, committee_id)?;
        committee.admin.require_auth();
        let rot_key = DataKey::Rotation(committee_id);
        if env.storage().persistent().has(&rot_key) {
            return Err(Error::RotationPending);
        }
        Self::validate_committee_members(&members)?;
        if threshold == 0 || threshold > members.len() {
            return Err(Error::InvalidConfig);
        }
        let executable_at = env
            .ledger()
            .timestamp()
            .saturating_add(committee.rotation_delay);
        let pending = PendingRotation {
            members,
            threshold,
            executable_at,
        };
        Self::persist(&env, &rot_key, &pending);
        RotationProposed {
            committee_id,
            executable_at,
        }
        .publish(&env);
        Ok(executable_at)
    }

    /// Permissionlessly executes a matured rotation for a committee, bumping its epoch.
    pub fn execute_rotation(env: Env, committee_id: u64) -> Result<u32, Error> {
        let mut committee: Committee = Self::load_committee(&env, committee_id)?;
        let rot_key = DataKey::Rotation(committee_id);
        let pending: PendingRotation = env
            .storage()
            .persistent()
            .get(&rot_key)
            .ok_or(Error::RotationNotReady)?;
        if env.ledger().timestamp() < pending.executable_at {
            return Err(Error::RotationNotReady);
        }
        env.storage().persistent().remove(&rot_key);
        let new_epoch = committee.epoch.checked_add(1).ok_or(Error::InvalidConfig)?;
        committee.epoch = new_epoch;
        committee.members = pending.members.clone();
        committee.threshold = pending.threshold;
        Self::persist(&env, &DataKey::Committee(committee_id), &committee);
        Self::persist(
            &env,
            &DataKey::MemberAt(committee_id, new_epoch),
            &(pending.members, pending.threshold),
        );
        // #297: record the timestamp at which the new epoch started.
        let epoch_start_key = DataKey::EpochStart(committee_id, new_epoch);
        Self::persist(&env, &epoch_start_key, &env.ledger().timestamp());
        RotationExecuted {
            committee_id,
            epoch: new_epoch,
        }
        .publish(&env);
        Ok(new_epoch)
    }

    /// Cancels a pending rotation for a committee (admin only).
    pub fn cancel_rotation(env: Env, committee_id: u64) -> Result<(), Error> {
        let committee: Committee = Self::load_committee(&env, committee_id)?;
        committee.admin.require_auth();
        let rot_key = DataKey::Rotation(committee_id);
        if !env.storage().persistent().has(&rot_key) {
            return Err(Error::RotationNotReady);
        }
        env.storage().persistent().remove(&rot_key);
        RotationCancelled { committee_id }.publish(&env);
        Ok(())
    }

    /// Reads committee state and extends its storage TTL.
    pub fn get_committee(env: Env, committee_id: u64) -> Result<Committee, Error> {
        Self::load_committee(&env, committee_id)
    }

    /// #297: Permissionlessly pins the committee epoch for a market to the
    /// epoch in force at `close_time`. Can be called by keepers right after
    /// close, before any rotation lands. Idempotent: if already pinned, the
    /// existing pin is kept. Must not run before close_time.
    pub fn pin_committee_epoch(env: Env, market_id: u64) -> Result<(u64, u32), Error> {
        let ref_spec: CommitteeRef = env
            .storage()
            .persistent()
            .get(&DataKey::CommitteeSpec(market_id))
            .ok_or(Error::MarketNotConfigured)?;
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        if env.ledger().timestamp() < market.close_time {
            return Err(Error::MarketNotClosed);
        }
        let snapshot = Self::pin_epoch_for_market(&env, market_id, &ref_spec, market.close_time)?;
        Ok((ref_spec.committee_id, snapshot.epoch))
    }

    /// #297: View returning the pinned (committee_id, epoch) for a market, or
    /// `None` if not yet pinned.
    pub fn market_committee_epoch(env: Env, market_id: u64) -> Option<(u64, u32)> {
        env.storage()
            .persistent()
            .get(&DataKey::MarketEpoch(market_id))
    }

    /// #297: View returning the members and threshold for a committee at a
    /// specific epoch, from the `MemberAt` snapshot.
    pub fn committee_members_at(
        env: Env,
        committee_id: u64,
        epoch: u32,
    ) -> Result<(Vec<Address>, u32), Error> {
        let key = DataKey::MemberAt(committee_id, epoch);
        let (members, threshold) = env
            .storage()
            .persistent()
            .get::<_, (Vec<Address>, u32)>(&key)
            .ok_or(Error::CommitteeNotFound)?;
        Ok((members, threshold))
    }

    /// Opens fallback signer attestation in a hybrid market if the feed failed past the deadline.
    pub fn open_fallback(env: Env, market_id: u64) -> Result<(), Error> {
        let config: HybridConfig = Self::load(&env, DataKey::Hybrid(market_id))?;
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        let now = env.ledger().timestamp();
        let fallback_deadline = market.close_time.saturating_add(config.fallback_after);
        if now < fallback_deadline {
            return Err(Error::DeadlineNotReached);
        }
        // If the price feed recovered and returns a valid price, resolve by price instead of opening fallback.
        match Self::price_outcome(&env, market_id, &config.price, market.close_time) {
            Ok((outcome, data, from_snapshot)) => {
                Self::settle_price(
                    &env,
                    &market_core,
                    market_id,
                    &outcome,
                    &data,
                    from_snapshot,
                )?;
                Ok(())
            }
            Err(err) => {
                Self::set_state(&env, market_id, ResolutionState::HybridFallbackOpen);
                FallbackOpened {
                    market_id,
                    opened_at: now,
                    last_error: err as u32,
                }
                .publish(&env);
                Ok(())
            }
        }
    }

    /// Configures the reasoning registry contract address and evidence policy (admin only).
    pub fn set_evidence_config(
        env: Env,
        registry: Address,
        policy: EvidencePolicy,
    ) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::EvidenceConfig, &(registry, policy));
        Ok(())
    }

    /// Reads the currently configured evidence settings, if any.
    pub fn evidence_config(env: Env) -> Option<(Address, EvidencePolicy)> {
        env.storage().instance().get(&DataKey::EvidenceConfig)
    }

    /// Total evidence citations recorded for `market_id`.
    pub fn evidence_count(env: Env, market_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::EvidenceCount(market_id))
            .unwrap_or(0)
    }

    /// Reads the evidence citation at `index` for `market_id`.
    pub fn evidence_at(env: Env, market_id: u64, index: u32) -> Result<AttestationEvidence, Error> {
        let key = DataKey::Evidence(market_id, index);
        let evidence: AttestationEvidence = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::EvidenceNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
        Ok(evidence)
    }

    /// Total proposal cancellations executed by the guardian for `market_id`.
    pub fn cancel_count(env: Env, market_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::Cancels(market_id))
            .unwrap_or(0)
    }

    /// Returns the guardian reason codes valid for `market_id` right now.
    /// Empty while a guardian act is scheduled on the market (any new act
    /// fails with `GuardianActPending`). See `guardian_options_v2` for whether
    /// each reason would act immediately or be scheduled.
    pub fn guardian_options(env: Env, market_id: u64) -> Vec<GuardianReason> {
        let mut reasons = Vec::new(&env);
        for option in Self::guardian_options_v2(env.clone(), market_id).iter() {
            reasons.push_back(option.reason);
        }
        reasons
    }

    /// #344: [`Self::guardian_options`] with, for each reason, whether using
    /// it is `delayed` (the market is at or above the veto threshold, so the
    /// act would be scheduled) or immediate.
    pub fn guardian_options_v2(env: Env, market_id: u64) -> Vec<GuardianOption> {
        let mut options = Vec::new(&env);
        if Self::resolution_state(&env, market_id).is_terminal()
            || env
                .storage()
                .persistent()
                .has(&DataKey::PendingGuardianAct(market_id))
        {
            return options;
        }
        let Ok(market_core) = Self::instance_get::<Address>(&env, DataKey::MarketCore) else {
            return options;
        };
        let Ok(market) =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))
        else {
            return options;
        };
        let delayed = Self::veto_config_internal(&env)
            .is_some_and(|v| market.sets_minted >= v.threshold_sets);
        let now = env.ledger().timestamp();
        for reason in [
            GuardianReason::DisputeUpheld,
            GuardianReason::UnrevealedSpec,
            GuardianReason::OracleUnavailable,
            GuardianReason::SignersStalled,
        ] {
            if Self::check_void(&env, market_id, &market, reason, now, None).is_ok() {
                options.push_back(GuardianOption { reason, delayed });
            }
        }
        options
    }

    /// Guardian action: withdraws an unfinalized signer proposal during the dispute window
    /// subject to a rate limit of MAX_CANCELS_PER_MARKET.
    ///
    /// Works the same for an `Invalid` proposal. Only the proposal is removed:
    /// attestations and per-outcome counts stay, so the next attestation that
    /// brings any outcome to threshold (for example a further `Yes` once
    /// `Yes` already has quorum) proposes again.
    ///
    /// #344: authenticated as the market's guardian (`market_guardian`), which
    /// must be an address here; a committee guardian uses
    /// `cancel_proposal_v2`. On a market at or above the veto threshold the
    /// cancel is scheduled instead (`GuardianActScheduled`).
    pub fn cancel_proposal(env: Env, market_id: u64, reason: GuardianReason) -> Result<(), Error> {
        Self::cancel_proposal_impl(&env, market_id, reason, None)
    }

    /// #344: [`Self::cancel_proposal`] for any guardian; `signers` carries a
    /// committee guardian's members (ignored for an address guardian).
    pub fn cancel_proposal_v2(
        env: Env,
        market_id: u64,
        reason: GuardianReason,
        signers: Vec<Address>,
    ) -> Result<(), Error> {
        Self::cancel_proposal_impl(&env, market_id, reason, Some(&signers))
    }

    /// Guardian action: voids a market subject to verified on-chain reason codes and grace periods.
    ///
    /// #344: authenticated as the market's guardian (address only; see
    /// `guardian_void_market_v2`). On a market at or above the veto
    /// threshold the void is scheduled; the open dispute bond is refunded
    /// only when the void executes.
    pub fn guardian_void_market(
        env: Env,
        market_id: u64,
        reason: GuardianReason,
    ) -> Result<(), Error> {
        Self::guardian_void_impl(&env, market_id, reason, None)
    }

    /// #344: [`Self::guardian_void_market`] for any guardian.
    pub fn guardian_void_market_v2(
        env: Env,
        market_id: u64,
        reason: GuardianReason,
        signers: Vec<Address>,
    ) -> Result<(), Error> {
        Self::guardian_void_impl(&env, market_id, reason, Some(&signers))
    }

    pub fn resolve_price(env: Env, market_id: u64) -> Result<Outcome, Error> {
        if env
            .storage()
            .persistent()
            .has(&DataKey::PriceTwap(market_id))
        {
            // TWAP markets resolve through the same entrypoint as scaled
            // ones (issue #27); `resolve_twap` is the explicit alias.
            return Self::resolve_twap(env, market_id);
        }
        if let Ok(scaled) = Self::load::<ScaledPriceConfig>(&env, DataKey::PriceScaled(market_id)) {
            if Self::resolution_state(&env, market_id).is_terminal() {
                return Err(Error::AlreadyFinalized);
            }
            let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
            return Self::settle_scaled(&env, &market_core, market_id, &scaled);
        }
        let (config, is_hybrid) = if let Ok(cfg) =
            Self::load::<PriceConfig>(&env, DataKey::Price(market_id))
        {
            (cfg, false)
        } else if let Ok(hybrid) = Self::load::<HybridConfig>(&env, DataKey::Hybrid(market_id)) {
            (hybrid.price, true)
        } else if let Ok(hybrid) = Self::load::<HybridConfigV2>(&env, DataKey::HybridV2(market_id)) {
            (hybrid.price, true)
        } else {
            return Err(Error::WrongMode);
        };
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        if env.ledger().timestamp() < market.close_time {
            return Err(Error::MarketNotClosed);
        }
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        // A stored snapshot takes precedence and skips the oracle call; see
        // `snapshot_price`.
        let (outcome, data, from_snapshot) =
            Self::price_outcome(&env, market_id, &config, market.close_time)?;
        if is_hybrid {
            if let Some(proposal) = Self::load_proposal(&env, market_id) {
                Self::remove_proposal(&env, market_id);
                FallbackSuperseded {
                    market_id,
                    proposal_outcome: proposal.outcome,
                }
                .publish(&env);
            }
        }
        Self::settle_price(
            &env,
            &market_core,
            market_id,
            &outcome,
            &data,
            from_snapshot,
        )?;
        Ok(outcome)
    }

    /// Resolves a [`TwapConfig`] market (issue #27). Same lifecycle as
    /// `resolve_price` (closed, not terminal), and markets already revealed
    /// as TWAP also resolve through `resolve_price`, which dispatches here.
    /// Non-TWAP markets are `WrongMode`.
    pub fn resolve_twap(env: Env, market_id: u64) -> Result<Outcome, Error> {
        if let Ok(config) = Self::load::<TwapConfig>(&env, DataKey::PriceTwap(market_id)) {
            if Self::resolution_state(&env, market_id).is_terminal() {
                return Err(Error::AlreadyFinalized);
            }
            let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
            return Self::settle_twap(&env, &market_core, market_id, &config);
        }
        Err(Error::WrongMode)
    }

    /// Samples the committed feed at every `resolution()`-aligned timestamp
    /// in `(close_time - window, close_time]` and computes the floored,
    /// time-weighted average with checked `i128` arithmetic. Returns
    /// `(twap, samples, first_ts, last_ts, outcome)`.
    ///
    /// Sampling details (issue #27):
    /// - Grid alignment reuses the #26 machinery: the newest queried
    ///   timestamp is `close_time - close_time % resolution()`, walked down
    ///   in `resolution()` steps while it stays inside the window.
    /// - Missing records (`None`) are skipped, not fatal; a trapping feed
    ///   or a failing `price` call is `PriceUnavailable`; `resolution()` of
    ///   0 is a broken feed (`InvalidPrice`, it would divide by zero).
    /// - The loop is capped at [`MAX_TWAP_SAMPLES`] *reads inspected* (not
    ///   samples found), so a window of absent records terminates bounded
    ///   and then fails the `min_samples`/gap checks below.
    /// - Records are kept keyed by their returned `timestamp`, duplicates
    ///   (a feed answering with the same record for several queries) are
    ///   counted once, and records outside the window or newer than
    ///   `close_time` are ignored / rejected like `validate_price` does.
    /// - Weights: each sample is weighted by the time until the next
    ///   sample; the newest sample is weighted `close_time - last_ts + 1`
    ///   so the closing second is included, the convention picked in ADR
    ///   0001 and applied consistently on both the numerator and the
    ///   denominator.
    /// - Any sample price `<= 0` is `InvalidPrice` (same rule as #26);
    ///   any `checked_mul`/`checked_add` overflow is `InvalidPrice`.
    /// - Floor division: the `AtOrAbove`/`AtOrBelow` comparison of
    ///   `compare_price` applies to the floored average.
    ///
    /// Issue #321: the walk is split into fetch and compute. Each slot's
    /// answer comes from the market's stored samples (`snapshot_twap_samples`)
    /// when present and from a live `price` read otherwise, and is fed in the
    /// same newest-to-oldest order to the shared [`twap_fold_slot`] /
    /// [`twap_finish`] steps that [`twap_from_slots`] also uses, so any split
    /// between stored and live slots yields exactly the full-live-read result.
    /// The grid period is the one pinned in `TwapGrid` when present; markets
    /// revealed before the pin existed fall back to the live `resolution()`.
    /// Returns the computation plus `(stored_slots, live_slots)`.
    fn twap_outcome(
        env: &Env,
        market_id: u64,
        config: &TwapConfig,
        close_time: u64,
    ) -> Result<((i128, u32, u64, u64, Outcome), u32, u32), Error> {
        let client = ReflectorPriceClient::new(env, &config.reflector);
        let res = Self::twap_resolution(env, market_id, config)?;
        let start = close_time.saturating_sub(config.window);
        let stored: Map<u64, TwapSlot> = env
            .storage()
            .persistent()
            .get(&DataKey::TwapSamples(market_id))
            .unwrap_or_else(|| Map::new(env));
        let mut samples: Vec<(u64, i128)> = Vec::new(env);
        let (mut from_store, mut from_live) = (0u32, 0u32);
        for ts in Self::twap_slots(env, close_time, config.window, res).iter() {
            let slot = match stored.get(ts) {
                Some(slot) => {
                    from_store += 1;
                    slot
                }
                None => {
                    from_live += 1;
                    match client.try_price(&config.asset, &ts) {
                        Ok(Ok(Some(data))) => TwapSlot::Record(data),
                        Ok(Ok(None)) => TwapSlot::Missing,
                        _ => return Err(Error::PriceUnavailable),
                    }
                }
            };
            Self::twap_fold_slot(&mut samples, close_time, start, &slot)?;
        }
        Ok((
            Self::twap_finish(config, close_time, start, &samples)?,
            from_store,
            from_live,
        ))
    }

    /// The grid period of a TWAP market: the pinned `TwapGrid` value, else the
    /// feed's live `resolution()` (markets revealed before #321). A zero
    /// period is a broken feed (`InvalidPrice`); a trapping one is
    /// `PriceUnavailable`.
    fn twap_resolution(env: &Env, market_id: u64, config: &TwapConfig) -> Result<u64, Error> {
        let resolution: u32 = match env
            .storage()
            .persistent()
            .get::<_, u32>(&DataKey::TwapGrid(market_id))
        {
            Some(pinned) => pinned,
            None => {
                let Ok(Ok(live)) =
                    ReflectorPriceClient::new(env, &config.reflector).try_resolution()
                else {
                    return Err(Error::PriceUnavailable);
                };
                live
            }
        };
        if resolution == 0 {
            return Err(Error::InvalidPrice);
        }
        Ok(resolution as u64)
    }

    /// The grid timestamps a TWAP resolution reads, newest to oldest: from
    /// `close_time - close_time % res` down while inside
    /// `(close_time - window, close_time]`, at most [`MAX_TWAP_SAMPLES`].
    fn twap_slots(env: &Env, close_time: u64, window: u64, res: u64) -> Vec<u64> {
        let mut slots = Vec::new(env);
        let start = close_time.saturating_sub(window);
        let mut ts = close_time - close_time % res;
        while ts > start && slots.len() < MAX_TWAP_SAMPLES {
            slots.push_back(ts);
            if ts < res {
                break;
            }
            ts -= res;
        }
        slots
    }

    /// Pure TWAP computation over a pre-built newest-to-oldest slot list
    /// (issue #321). The live and stored paths both go through the same
    /// [`twap_fold_slot`] / [`twap_finish`] steps, so this is the reference
    /// the equivalence property test compares against.
    #[cfg_attr(not(test), allow(dead_code))]
    fn twap_from_slots(
        env: &Env,
        config: &TwapConfig,
        close_time: u64,
        slots: &Vec<(u64, TwapSlot)>,
    ) -> Result<(i128, u32, u64, u64, Outcome), Error> {
        let start = close_time.saturating_sub(config.window);
        let mut samples: Vec<(u64, i128)> = Vec::new(env);
        for (_, slot) in slots.iter() {
            Self::twap_fold_slot(&mut samples, close_time, start, &slot)?;
        }
        Self::twap_finish(config, close_time, start, &samples)
    }

    /// Validates one slot answer and adds it to the oldest-first sample list.
    /// Order-dependent by design: the dedup compares with the newest kept
    /// sample, exactly as the original single-pass walk did.
    fn twap_fold_slot(
        samples: &mut Vec<(u64, i128)>,
        close_time: u64,
        start: u64,
        slot: &TwapSlot,
    ) -> Result<(), Error> {
        let TwapSlot::Record(data) = slot else {
            return Ok(());
        };
        if data.price <= 0 {
            return Err(Error::InvalidPrice);
        }
        if data.timestamp > close_time {
            return Err(Error::StalePrice);
        }
        if data.timestamp > start {
            // Keep the ascending invariant and count each distinct timestamp
            // once: samples collected so far all have timestamp > this slot's
            // query, so an already-seen or newer timestamp is a duplicate of a
            // record the walk counted already.
            let duplicate = samples
                .get(0)
                .is_some_and(|(head, _)| data.timestamp >= head);
            if !duplicate {
                samples.push_front((data.timestamp, data.price));
            }
        }
        Ok(())
    }

    /// `min_samples`, the three gap checks and the floored time-weighted
    /// average over the collected oldest-first samples.
    fn twap_finish(
        config: &TwapConfig,
        close_time: u64,
        start: u64,
        samples: &Vec<(u64, i128)>,
    ) -> Result<(i128, u32, u64, u64, Outcome), Error> {
        let count = samples.len();
        if count < config.min_samples || count == 0 {
            return Err(Error::StalePrice);
        }
        // Gap checks, all three kinds (issue #27 step 3): window start to
        // first sample, every consecutive pair, last sample to close_time.
        let (first_ts, _) = samples.get(0).unwrap();
        let (last_ts, _) = samples.get(count - 1).unwrap();
        if first_ts - start > config.max_gap || close_time - last_ts > config.max_gap {
            return Err(Error::StalePrice);
        }
        for i in 1..count {
            let (prev, _) = samples.get(i - 1).unwrap();
            let (next, _) = samples.get(i).unwrap();
            if next - prev > config.max_gap {
                return Err(Error::StalePrice);
            }
        }

        let mut weighted_sum: i128 = 0;
        let mut total_weight: u64 = 0;
        for i in 0..count {
            let (sample_ts, sample_price) = samples.get(i).unwrap();
            let next_ts = if i + 1 < count {
                samples.get(i + 1).unwrap().0
            } else {
                close_time.saturating_add(1)
            };
            // dt >= 1 always: timestamps are strictly ascending and
            // sample_ts <= close_time < close_time + 1.
            let dt = next_ts - sample_ts;
            total_weight = total_weight.checked_add(dt).ok_or(Error::InvalidPrice)?;
            let term = sample_price
                .checked_mul(dt as i128)
                .ok_or(Error::InvalidPrice)?;
            weighted_sum = weighted_sum.checked_add(term).ok_or(Error::InvalidPrice)?;
        }
        let twap = weighted_sum
            .checked_div(total_weight as i128)
            .ok_or(Error::InvalidPrice)?;
        let outcome = Self::compare_price(&config.direction, twap, config.threshold);
        Ok((twap, count, first_ts, last_ts, outcome))
    }

    /// Permissionless TWAP sample snapshot (issue #321). Records the answers
    /// of up to `min(max_reads, MAX_TWAP_SNAPSHOT_READS)` not-yet-stored grid
    /// slots whose timestamp has already passed, so a TWAP market still
    /// resolves after the feed's bounded history has aged its oldest records
    /// out. `caller` only authorizes being recorded as the snapshotter.
    ///
    /// - Allowed before close for slots already in the past: their answer is
    ///   final.
    /// - Slots are read oldest first, because the oldest records age out of
    ///   the feed first.
    /// - A record is validated as resolution would (`price > 0` else
    ///   `InvalidPrice`, `timestamp <= close_time` else `StalePrice`) and must
    ///   not be newer than its slot query (`StalePrice`); an invalid record
    ///   aborts the call and is never stored.
    /// - "No record" is stored as `Missing` only once `slot_ts <= now - res`,
    ///   so a record that is about to be published is not frozen as absent.
    /// - Markets revealed before the grid pin existed freeze the live
    ///   `resolution()` into `TwapGrid` on the first call.
    ///
    /// Storing the correct answer early cannot change the outcome (the
    /// computation is identical either way), so the entrypoint cannot be used
    /// to grief. Returns the number of slots stored by this call.
    pub fn snapshot_twap_samples(
        env: Env,
        market_id: u64,
        caller: Address,
        max_reads: u32,
    ) -> Result<u32, Error> {
        caller.require_auth();
        let config: TwapConfig = env
            .storage()
            .persistent()
            .get(&DataKey::PriceTwap(market_id))
            .ok_or(Error::WrongMode)?;
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let close_time = Self::market_close_time(&env, market_id)?;
        let grid_key = DataKey::TwapGrid(market_id);
        let res = Self::twap_resolution(&env, market_id, &config)?;
        if !env.storage().persistent().has(&grid_key) {
            Self::persist_market(&env, &grid_key, &(res as u32), close_time);
        }
        let now = env.ledger().timestamp();
        let key = DataKey::TwapSamples(market_id);
        let mut stored: Map<u64, TwapSlot> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Map::new(&env));
        let client = ReflectorPriceClient::new(&env, &config.reflector);
        let budget = max_reads.min(MAX_TWAP_SNAPSHOT_READS);
        let slots = Self::twap_slots(&env, close_time, config.window, res);
        let (mut reads, mut added) = (0u32, 0u32);
        // Oldest first: walk the newest-to-oldest grid backwards.
        for i in (0..slots.len()).rev() {
            if reads >= budget {
                break;
            }
            let ts = slots.get_unchecked(i);
            if ts > now || stored.contains_key(ts) {
                continue;
            }
            reads += 1;
            let slot = match client.try_price(&config.asset, &ts) {
                Ok(Ok(Some(data))) => {
                    if data.price <= 0 {
                        return Err(Error::InvalidPrice);
                    }
                    if data.timestamp > close_time || data.timestamp > ts {
                        return Err(Error::StalePrice);
                    }
                    TwapSlot::Record(data)
                }
                Ok(Ok(None)) => {
                    if ts.saturating_add(res) > now {
                        continue;
                    }
                    TwapSlot::Missing
                }
                _ => return Err(Error::PriceUnavailable),
            };
            stored.set(ts, slot);
            added += 1;
        }
        if added > 0 {
            Self::persist_market(&env, &key, &stored, close_time);
        }
        TwapSamplesSnapshotted {
            market_id,
            stored: added,
            total: stored.len(),
            taken_by: caller,
        }
        .publish(&env);
        Ok(added)
    }

    /// The TWAP grid samples stored by `snapshot_twap_samples`, keyed by slot
    /// timestamp.
    pub fn twap_samples(env: Env, market_id: u64) -> Map<u64, TwapSlot> {
        env.storage()
            .persistent()
            .get(&DataKey::TwapSamples(market_id))
            .unwrap_or_else(|| Map::new(&env))
    }

    /// The grid period pinned for a TWAP market, if any.
    pub fn twap_grid(env: Env, market_id: u64) -> Option<u32> {
        env.storage()
            .persistent()
            .get(&DataKey::TwapGrid(market_id))
    }

    /// The record and decimals pinned for a scaled market by `snapshot_price`.
    pub fn scaled_snapshot(env: Env, market_id: u64) -> Option<ScaledSnapshot> {
        env.storage()
            .persistent()
            .get(&DataKey::ScaledSnapshot(market_id))
    }

    /// Settles a [`TwapConfig`] market: same lifecycle preconditions as
    /// `settle_scaled`, then the shared `settle_price` finalize with the
    /// averaged price stamped at the newest sample, alongside the dedicated
    /// [`TwapResolution`] event (the dual-event pattern #26 established with
    /// [`PriceResolutionScaled`]). TWAP markets do not use `snapshot_price`
    /// (a single record is exactly what issue #27 exists to avoid); they pin
    /// grid samples through `snapshot_twap_samples` instead (issue #321),
    /// reported in [`PriceResolutionSource`].
    fn settle_twap(
        env: &Env,
        market_core: &Address,
        market_id: u64,
        config: &TwapConfig,
    ) -> Result<Outcome, Error> {
        let market = MarketCoreClient::new(env, market_core).get_market(&market_id);
        if env.ledger().timestamp() < market.close_time {
            return Err(Error::MarketNotClosed);
        }
        let ((twap, samples, first_ts, last_ts, outcome), stored_slots, live_slots) =
            Self::twap_outcome(env, market_id, config, market.close_time)?;
        Self::settle_price(
            env,
            market_core,
            market_id,
            &outcome,
            &PriceData {
                price: twap,
                timestamp: last_ts,
            },
            stored_slots > 0,
        )?;
        PriceResolutionSource {
            market_id,
            from_snapshot: stored_slots > 0,
            stored_slots,
            live_slots,
        }
        .publish(env);
        TwapResolution {
            market_id,
            twap,
            samples,
            first_ts,
            last_ts,
            outcome: outcome.clone(),
        }
        .publish(env);
        Ok(outcome)
    }

    /// The live-read outcome of a [`ScaledPriceConfig`] rule: grid-aligned
    /// feed read, the feed's `decimals()`, and both sides rescaled to
    /// `max(feed_decimals, threshold_decimals)`. Returns the outcome, the raw
    /// record, the feed's decimals and the rescaled threshold (for
    /// [`PriceResolutionScaled`]).
    ///
    /// Issue #321: a [`ScaledSnapshot`] pinned by `snapshot_price` takes
    /// precedence (re-validated against `max_staleness`, no oracle call), so
    /// neither the feed forgetting the record nor a later `decimals()` change
    /// can alter the comparison. The trailing flag reports snapshot use.
    fn scaled_price_outcome(
        env: &Env,
        market_id: u64,
        config: &ScaledPriceConfig,
        close_time: u64,
    ) -> Result<(Outcome, PriceData, u32, i128, bool), Error> {
        let (data, feed_decimals, from_snapshot) = match env
            .storage()
            .persistent()
            .get::<_, ScaledSnapshot>(&DataKey::ScaledSnapshot(market_id))
        {
            Some(snap) => {
                Self::validate_price(config.max_staleness, close_time, &snap.data)?;
                (snap.data, snap.feed_decimals, true)
            }
            None => {
                let (data, decimals) = Self::read_scaled_feed(env, config, close_time)?;
                (data, decimals, false)
            }
        };
        let (price_scaled, threshold_scaled) = Self::rescale(
            data.price,
            feed_decimals,
            config.threshold,
            config.threshold_decimals,
        )?;
        let outcome = Self::compare_price(&config.direction, price_scaled, threshold_scaled);
        Ok((
            outcome,
            data,
            feed_decimals,
            threshold_scaled,
            from_snapshot,
        ))
    }

    /// Live grid read plus the feed's `decimals()`, in one place so the
    /// snapshot and resolution paths read exactly the same data.
    fn read_scaled_feed(
        env: &Env,
        config: &ScaledPriceConfig,
        close_time: u64,
    ) -> Result<(PriceData, u32), Error> {
        let data = Self::read_feed_on_grid(
            env,
            &config.reflector,
            &config.asset,
            config.max_staleness,
            close_time,
        )?;
        let Ok(Ok(feed_decimals)) =
            ReflectorPriceClient::new(env, &config.reflector).try_decimals()
        else {
            return Err(Error::PriceUnavailable);
        };
        Ok((data, feed_decimals))
    }

    /// The committed price rule's outcome at `close_time`, covering all four
    /// price shapes (legacy `Price`, the `Hybrid` price leg, `PriceScaled`
    /// and `PriceTwap`). Guardian and availability paths use it so "feed
    /// unusable" is one uniform check; snapshot precedence works exactly as
    /// in `resolve_price` for the legacy shapes.
    fn committed_price_outcome(
        env: &Env,
        market_id: u64,
        close_time: u64,
    ) -> Result<(Outcome, PriceData, bool), Error> {
        let storage = env.storage().persistent();
        if let Some(cfg) = storage.get::<_, PriceConfig>(&DataKey::Price(market_id)) {
            return Self::price_outcome(env, market_id, &cfg, close_time);
        }
        if let Some(h) = storage.get::<_, HybridConfig>(&DataKey::Hybrid(market_id)) {
            return Self::price_outcome(env, market_id, &h.price, close_time);
        }
        if let Some(h) = storage.get::<_, HybridConfigV2>(&DataKey::HybridV2(market_id)) {
            return Self::price_outcome(env, market_id, &h.price, close_time);
        }
        if let Some(s) = storage.get::<_, ScaledPriceConfig>(&DataKey::PriceScaled(market_id)) {
            let (outcome, data, _feed_decimals, _threshold_scaled, from_snapshot) =
                Self::scaled_price_outcome(env, market_id, &s, close_time)?;
            return Ok((outcome, data, from_snapshot));
        }
        if let Some(t) = storage.get::<_, TwapConfig>(&DataKey::PriceTwap(market_id)) {
            let ((twap, _n, _first, last, outcome), stored, _live) =
                Self::twap_outcome(env, market_id, &t, close_time)?;
            return Ok((
                outcome,
                PriceData {
                    price: twap,
                    timestamp: last,
                },
                stored > 0,
            ));
        }
        Err(Error::WrongMode)
    }

    /// Settles a [`ScaledPriceConfig`] market: the same grid-aligned feed
    /// read as legacy mode, then both sides of the comparison are rescaled to
    /// `max(feed_decimals, threshold_decimals)` before applying the
    /// direction. Emits the unchanged [`PriceResolution`]/[`PriceResolutionV2`]
    /// events plus [`PriceResolutionScaled`] with the decimals metadata
    /// (issue #26). A [`ScaledSnapshot`] pinned by `snapshot_price` is
    /// preferred over a live read (issue #321); [`PriceResolutionSource`]
    /// reports which was used.
    fn settle_scaled(
        env: &Env,
        market_core: &Address,
        market_id: u64,
        config: &ScaledPriceConfig,
    ) -> Result<Outcome, Error> {
        let market = MarketCoreClient::new(env, market_core).get_market(&market_id);
        if env.ledger().timestamp() < market.close_time {
            return Err(Error::MarketNotClosed);
        }
        let (outcome, data, feed_decimals, threshold_scaled, from_snapshot) =
            Self::scaled_price_outcome(env, market_id, config, market.close_time)?;
        Self::settle_price(env, market_core, market_id, &outcome, &data, from_snapshot)?;
        PriceResolutionSource {
            market_id,
            from_snapshot,
            stored_slots: from_snapshot as u32,
            live_slots: (!from_snapshot) as u32,
        }
        .publish(env);
        PriceResolutionScaled {
            market_id,
            raw_price: data.price,
            feed_decimals,
            threshold_scaled,
            lookup_timestamp: data.timestamp,
            outcome: outcome.clone(),
        }
        .publish(env);
        Ok(outcome)
    }

    /// Pins the committed feed's price for `close_time` in resolver storage,
    /// so `resolve_price` still works after the oracle's bounded history has
    /// aged that record out (SEP-40 `price(asset, timestamp)` returns `None`
    /// outside the retained window). Permissionless: `caller` only authorizes
    /// being recorded as `taken_by`.
    ///
    /// Callable any time after `close_time` while the market is unresolved,
    /// but in practice it must run within the oracle's retention window (see
    /// `docs/architecture.md`, "Oracle history retention"). The first valid
    /// snapshot wins (`SnapshotExists` afterwards): for a fixed
    /// `(asset, close_time)` the answer is deterministic, and freezing it
    /// deliberately prefers determinism over an oracle later rewriting
    /// history. A price `resolve_price` would reject is never stored.
    ///
    /// Issue #321: `PriceScaled` markets are supported too. Their snapshot
    /// ([`ScaledSnapshot`], under its own key) pins the grid record *and* the
    /// feed's `decimals()` read in the same call, so a later decimals change
    /// cannot alter the rescaled comparison. TWAP markets are still
    /// `WrongMode`: use `snapshot_twap_samples`.
    pub fn snapshot_price(env: Env, market_id: u64, caller: Address) -> Result<PriceData, Error> {
        caller.require_auth();
        if let Some(scaled) = env
            .storage()
            .persistent()
            .get::<_, ScaledPriceConfig>(&DataKey::PriceScaled(market_id))
        {
            return Self::snapshot_scaled(&env, market_id, caller, &scaled);
        }
        let config = Self::price_config(&env, market_id)?;
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        let now = env.ledger().timestamp();
        if now < market.close_time {
            return Err(Error::MarketNotClosed);
        }
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let key = DataKey::Snapshot(market_id);
        if env.storage().persistent().has(&key) {
            return Err(Error::SnapshotExists);
        }
        let data = Self::read_feed(&env, &config, market.close_time)?;
        Self::persist(
            &env,
            &key,
            &PriceSnapshot {
                data: data.clone(),
                taken_at: now,
                taken_by: caller.clone(),
            },
        );
        PriceSnapshotted {
            market_id,
            price: data.price,
            price_timestamp: data.timestamp,
            taken_by: caller,
        }
        .publish(&env);
        Ok(data)
    }

    fn snapshot_scaled(
        env: &Env,
        market_id: u64,
        caller: Address,
        config: &ScaledPriceConfig,
    ) -> Result<PriceData, Error> {
        let close_time = Self::market_close_time(env, market_id)?;
        let now = env.ledger().timestamp();
        if now < close_time {
            return Err(Error::MarketNotClosed);
        }
        if Self::resolution_state(env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let key = DataKey::ScaledSnapshot(market_id);
        if env.storage().persistent().has(&key) {
            return Err(Error::SnapshotExists);
        }
        let (data, feed_decimals) = Self::read_scaled_feed(env, config, close_time)?;
        // Never store a pair resolution would reject.
        Self::rescale(
            data.price,
            feed_decimals,
            config.threshold,
            config.threshold_decimals,
        )?;
        Self::persist_market(
            env,
            &key,
            &ScaledSnapshot {
                data: data.clone(),
                feed_decimals,
                taken_at: now,
                taken_by: caller.clone(),
            },
            close_time,
        );
        PriceSnapshotted {
            market_id,
            price: data.price,
            price_timestamp: data.timestamp,
            taken_by: caller,
        }
        .publish(env);
        Ok(data)
    }

    /// The price pinned by `snapshot_price`, if any.
    pub fn snapshot(env: Env, market_id: u64) -> Option<PriceSnapshot> {
        env.storage()
            .persistent()
            .get(&DataKey::Snapshot(market_id))
    }

    /// The feed's newest observation (`lastprice`) for the market's committed
    /// asset: a read-only health check for keepers before calling
    /// `resolve_price`. Resolution never consults it (issue #26): a live
    /// `lastprice` can be fresher than `close_time`, and the historical grid
    /// lookup is the only settlement source. A trapping feed or a feed with
    /// no record is `PriceUnavailable`; signer-mode markets are `WrongMode`.
    pub fn preview_price(env: Env, market_id: u64) -> Result<PriceData, Error> {
        let config = Self::price_config(&env, market_id)?;
        let Ok(Ok(Some(data))) =
            ReflectorPriceClient::new(&env, &config.reflector).try_lastprice(&config.asset)
        else {
            return Err(Error::PriceUnavailable);
        };
        Ok(data)
    }

    /// When `expire_market` becomes callable for `market_id`: `close_time` plus
    /// [`RESOLUTION_GRACE_SECS`]. Needs only market-core's `close_time`, so it
    /// is known before (and without) a spec reveal.
    pub fn resolution_deadline(env: Env, market_id: u64) -> Result<u64, Error> {
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        Ok(Self::deadline(&market))
    }

    /// Permissionless liveness fallback: once `resolution_deadline` has passed,
    /// anyone may void a market that is still unresolved, so collateral is
    /// never locked behind a missing reveal, a dead feed or silent signers.
    ///
    /// Resolution is preferred over voiding. A price market whose feed is
    /// valid right now is *resolved* instead (so a stalled caller can never
    /// force a void on a resolvable market), and a market with a pending
    /// signer proposal is refused with `ResolutionAvailable` until
    /// `finalize_signers` settles it.
    pub fn expire_market(env: Env, market_id: u64) -> Result<(), Error> {
        Self::assert_not_disputed(&env, market_id)?;
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let core = MarketCoreClient::new(&env, &market_core);
        let market = core_call(core.try_get_market(&market_id))?;
        let deadline = Self::deadline(&market);
        if env.ledger().timestamp() < deadline {
            return Err(Error::DeadlineNotReached);
        }

        let mode = Self::expiry_mode(&env, market_id);
        match mode {
            ExpiryMode::Price => {
                if let Ok(twap) = Self::load::<TwapConfig>(&env, DataKey::PriceTwap(market_id)) {
                    match Self::settle_twap(&env, &market_core, market_id, &twap) {
                        Ok(_) => return Ok(()),
                        // Same uniform feed-unusable set as scaled/legacy
                        // below (issue #27 mirrors #26 here).
                        Err(Error::PriceUnavailable | Error::StalePrice | Error::InvalidPrice) => {}
                        Err(other) => return Err(other),
                    }
                } else if let Ok(scaled) =
                    Self::load::<ScaledPriceConfig>(&env, DataKey::PriceScaled(market_id))
                {
                    match Self::settle_scaled(&env, &market_core, market_id, &scaled) {
                        Ok(_) => return Ok(()),
                        // Only an unusable feed lets the market expire; any
                        // other error (e.g. NotInitialized) is a real fault.
                        // InvalidPrice counts as unusable since #26: a zeroed
                        // or negative feed must not block the void forever.
                        Err(Error::PriceUnavailable | Error::StalePrice | Error::InvalidPrice) => {}
                        Err(other) => return Err(other),
                    }
                } else {
                    let config: PriceConfig = Self::load(&env, DataKey::Price(market_id))?;
                    match Self::price_outcome(&env, market_id, &config, market.close_time) {
                        Ok((outcome, data, from_snapshot)) => {
                            Self::settle_price(
                                &env,
                                &market_core,
                                market_id,
                                &outcome,
                                &data,
                                from_snapshot,
                            )?;
                            return Ok(());
                        }
                        // Only an unusable feed lets the market expire; any
                        // other error (e.g. NotInitialized) is a real fault.
                        // InvalidPrice counts as unusable since #26: a zeroed
                        // or negative feed must not block the void forever.
                        Err(Error::PriceUnavailable | Error::StalePrice | Error::InvalidPrice) => {}
                        Err(other) => return Err(other),
                    }
                }
            }
            ExpiryMode::Signers if Self::has_valid_proposal(&env, market_id)? => {
                return Err(Error::ResolutionAvailable);
            }
            ExpiryMode::Signers | ExpiryMode::Unrevealed => {}
        }

        core_call(core.try_void_market(&market_id))?;
        Self::set_state(&env, market_id, ResolutionState::Expired);
        Self::bump_market_entries(&env, market_id, market.close_time);
        MarketExpired {
            market_id,
            close_time: market.close_time,
            deadline,
            mode,
        }
        .publish(&env);
        Ok(())
    }

    /// Records `signer`'s vote for `outcome` (allowed only once `close_time`
    /// has passed). `Invalid` claims the question is unanswerable; an
    /// `Invalid` proposal finalizes by voiding the market.
    ///
    /// Split votes: every outcome, `Invalid` included, has its own counter,
    /// and a signer is deduplicated per `(outcome, signer)`, so one signer may
    /// attest several outcomes (existing behaviour, extended to `Invalid`).
    /// The first outcome to reach threshold becomes the proposal and later
    /// `Yes`/`No` quorums never move it. The one exception: `Invalid` reaching
    /// threshold replaces a pending `Yes`/`No` proposal and restarts the
    /// dispute window, because a quorum saying the question cannot be
    /// answered outranks an answer to it. An `Invalid` proposal is never
    /// replaced. (Requiring `Invalid` to beat every other count is a possible
    /// follow-up.)
    pub fn attest(
        env: Env,
        market_id: u64,
        signer: Address,
        outcome: AttestedOutcome,
    ) -> Result<(), Error> {
        signer.require_auth();
        Self::record_attestation(&env, market_id, signer, outcome, None)
    }

    /// Attests to an outcome backed by an on-chain reasoning trace in reasoning-registry.
    pub fn attest_with_evidence(
        env: Env,
        market_id: u64,
        signer: Address,
        outcome: AttestedOutcome,
        trace_id: u64,
    ) -> Result<(), Error> {
        signer.require_auth();
        Self::record_attestation(&env, market_id, signer, outcome, Some(trace_id))
    }

    /// Counts Ed25519 signatures from a weighted committee. Permissionless: the
    /// signatures, not the submitter, carry the authority. Each signature is
    /// over the message built by `attestation_message`; non-members and keys
    /// that already signed this round (for either outcome) are skipped, and a
    /// single invalid signature aborts the whole batch, so submitters should
    /// pre-filter with a verifier. Once the accumulated weight for `outcome`
    /// first reaches the threshold a proposal is recorded and the dispute
    /// window starts; later calls never move it.
    pub fn submit_signatures(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        round: u32,
        sigs: Vec<(BytesN<32>, BytesN<64>)>,
    ) -> Result<(), Error> {
        if env
            .storage()
            .instance()
            .get::<_, bool>(&DataKey::AttestV1Disabled)
            .unwrap_or(false)
        {
            return Err(Error::WrongMode);
        }
        Self::count_weighted_signatures(
            &env,
            market_id,
            AttestedOutcome::from_market(&outcome),
            round,
            sigs,
            1,
        )
    }

    /// Version 2 of [`Resolver::submit_signatures`] (issue #326): the signed
    /// message is built by `attestation_message_v2`, whose outcome byte can
    /// encode [`AttestedOutcome::Invalid`], so a weighted committee can void a
    /// market whose question turned out to be unanswerable.
    ///
    /// Same preconditions as v1. A key signs at most once per round across
    /// every outcome *and* both message versions (no equivocation); v1 and v2
    /// signatures for the same Yes/No outcome in one round add up. An
    /// `Invalid` weight crossing the threshold displaces a pending Yes/No
    /// proposal once, the same rule address-based signers follow. A v1
    /// signature submitted here (or a v2 one to `submit_signatures`) fails
    /// verification and aborts the batch, so pre-verify off-chain.
    pub fn submit_signatures_v2(
        env: Env,
        market_id: u64,
        outcome: AttestedOutcome,
        round: u32,
        sigs: Vec<(BytesN<32>, BytesN<64>)>,
    ) -> Result<(), Error> {
        Self::count_weighted_signatures(&env, market_id, outcome, round, sigs, 2)
    }

    /// One-way switch that retires the v1 attestation message (issue #326):
    /// afterwards `submit_signatures` returns `WrongMode` and only
    /// `submit_signatures_v2` is accepted. Admin only; in deployment the
    /// admin is the governance timelock, so the switch is itself delayed.
    /// There is deliberately no way to turn v1 back on.
    pub fn disable_attest_v1(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::AttestV1Disabled, &true);
        ttl::bump_instance(&env);
        Ok(())
    }

    /// Whether `disable_attest_v1` has run.
    pub fn attest_v1_disabled(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::AttestV1Disabled)
            .unwrap_or(false)
    }

    /// Accumulated weight for `outcome` in `round` across both message
    /// versions (issue #326).
    pub fn signature_weight(env: Env, market_id: u64, round: u32, outcome: AttestedOutcome) -> u32 {
        Self::round_weight_v2(&env, market_id, round, outcome)
    }

    /// Shared body of `submit_signatures` (version 1) and
    /// `submit_signatures_v2` (version 2).
    fn count_weighted_signatures(
        env: &Env,
        market_id: u64,
        outcome: AttestedOutcome,
        round: u32,
        sigs: Vec<(BytesN<32>, BytesN<64>)>,
        version: u32,
    ) -> Result<(), Error> {
        let config: WeightedKeyConfig = Self::load(env, DataKey::WeightedKeys(market_id))?;
        if Self::resolution_state(env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        if sigs.len() > MAX_SIGS_PER_CALL {
            return Err(Error::TooManySignatures);
        }
        if round != Self::round(env, market_id) {
            return Err(Error::StaleRound);
        }
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(env, &market_core).try_get_market(&market_id))?;
        if env.ledger().timestamp() < market.close_time {
            return Err(Error::MarketNotClosed);
        }

        let message = if version == 1 {
            // v1 can only carry Yes/No: `outcome` came from a market-core Outcome.
            let Some(o) = outcome.to_market() else {
                return Err(Error::WrongMode);
            };
            Self::attestation_message(env, market_id, round, &o, &market.resolution_hash)
        } else {
            Self::attestation_message_v2(env, market_id, round, &outcome, &market.resolution_hash)
        };
        let storage = env.storage().persistent();
        let before = Self::round_weight_v2(env, market_id, round, outcome);
        let mut added: u32 = 0;
        for (pubkey, signature) in sigs.iter() {
            let Some(key_weight) = Self::weight_of(&config, &pubkey) else {
                continue;
            };
            if Self::has_signed(env, market_id, round, &pubkey) {
                continue;
            }
            env.crypto().ed25519_verify(&pubkey, &message, &signature);
            if version == 1 {
                let o = outcome.to_market().ok_or(Error::WrongMode)?;
                Self::persist(env, &DataKey::SigSeen(market_id, round, pubkey.clone()), &o);
            } else {
                Self::persist(
                    env,
                    &DataKey::SigSeenV2(market_id, round, pubkey.clone()),
                    &outcome,
                );
            }
            added = added.checked_add(key_weight).ok_or(Error::InvalidConfig)?;
        }
        if added == 0 {
            return Ok(());
        }
        // Each version writes only its own tally key, so a mixed round is
        // summed by `round_weight_v2` and never double-counted.
        if version == 1 {
            let o = outcome.to_market().ok_or(Error::WrongMode)?;
            let legacy = Self::round_weight(env, market_id, round, &o);
            Self::persist(
                env,
                &DataKey::Weight(market_id, round, o),
                &(legacy + added),
            );
        } else {
            let key = DataKey::WeightV2(market_id, round, outcome);
            let v2: u32 = storage.get(&key).unwrap_or(0);
            Self::persist(env, &key, &(v2 + added));
        }
        let weight = before + added;
        SignaturesSubmitted {
            market_id,
            round,
            outcome,
            added_weight: added,
            version,
        }
        .publish(env);

        let crossed = before < config.weight_threshold && weight >= config.weight_threshold;
        // Address-based split-vote rule (see `record_attestation`): an Invalid
        // quorum may displace a pending Yes/No proposal, once.
        let may_propose = match Self::load_proposal(env, market_id) {
            None => true,
            Some(pending) => {
                outcome == AttestedOutcome::Invalid && pending.outcome != AttestedOutcome::Invalid
            }
        };
        if crossed && may_propose {
            Self::propose(env, market_id, outcome);
        }
        Ok(())
    }

    /// Read-only membership view (issue #322): the role `who` (or any of its
    /// Ed25519 `keys`, for weighted-key markets) has in resolving
    /// `market_id`. Checks `SignerConfig.signers` for Signers, Disputable and
    /// the hybrid signer fallback, the bound committee epoch's members for
    /// committee markets (the would-be pin before the first attestation), and
    /// the weighted key set for weighted markets. Membership wins over the
    /// guardian role; the resolver admin is otherwise `Guardian`. At most
    /// `MAX_WEIGHTED_SIGNERS` keys are inspected. Writes nothing, including
    /// TTL bumps.
    pub fn resolution_role(
        env: Env,
        market_id: u64,
        who: Address,
        keys: Vec<BytesN<32>>,
    ) -> ResolutionRole {
        let role = Self::member_role(&env, market_id, &who, &keys);
        if role != ResolutionRole::None {
            return role;
        }
        match env.storage().instance().get::<_, Address>(&DataKey::Admin) {
            Some(admin) if admin == who => ResolutionRole::Guardian,
            _ => ResolutionRole::None,
        }
    }

    fn member_role(
        env: &Env,
        market_id: u64,
        who: &Address,
        keys: &Vec<BytesN<32>>,
    ) -> ResolutionRole {
        let signer = |list: &Vec<Address>| {
            if Self::contains(list, who) {
                ResolutionRole::Signer
            } else {
                ResolutionRole::None
            }
        };
        let weighted = |cfg: &WeightedKeyConfig| {
            for key in keys.iter().take(MAX_WEIGHTED_SIGNERS as usize) {
                if let Some(w) = Self::weight_of(cfg, &key) {
                    return ResolutionRole::WeightedKey(w);
                }
            }
            ResolutionRole::None
        };
        let committee = |snapshot: Result<CommitteeSnapshot, Error>| match snapshot {
            Ok(snap) if Self::contains(&snap.members, who) => {
                ResolutionRole::CommitteeMember(snap.epoch)
            }
            _ => ResolutionRole::None,
        };
        let storage = env.storage().persistent();
        if let Some(cfg) = storage.get::<_, SignerConfig>(&DataKey::Signers(market_id)) {
            return signer(&cfg.signers);
        }
        if let Some(cfg) = storage.get::<_, DisputableSignerConfig>(&DataKey::Disputable(market_id))
        {
            return signer(&cfg.signers);
        }
        if let Some(cfg) = storage.get::<_, HybridConfig>(&DataKey::Hybrid(market_id)) {
            return signer(&cfg.fallback.signers);
        }
        if let Some(cfg) = storage.get::<_, WeightedKeyConfig>(&DataKey::WeightedKeys(market_id)) {
            return weighted(&cfg);
        }
        if let Some(ref_spec) = storage.get::<_, CommitteeRef>(&DataKey::CommitteeSpec(market_id)) {
            let snap = Self::market_close_time(env, market_id)
                .and_then(|close| Self::committee_snapshot(env, market_id, &ref_spec, close));
            return committee(snap);
        }
        if let Some(cfg) = storage.get::<_, HybridConfigV2>(&DataKey::HybridV2(market_id)) {
            return match &cfg.fallback {
                FallbackAuthority::Signers(s) => signer(&s.signers),
                FallbackAuthority::WeightedKeys(w) => weighted(w),
                FallbackAuthority::Committee(ref_spec) => {
                    let snap = Self::market_close_time(env, market_id).and_then(|close| {
                        Self::committee_snapshot(env, market_id, ref_spec, close)
                    });
                    committee(snap)
                }
            };
        }
        ResolutionRole::None
    }

    /// Current attestation round of a weighted-key market; the `round`
    /// argument of `submit_signatures` and part of every signed message.
    pub fn current_round(env: Env, market_id: u64) -> u32 {
        Self::round(&env, market_id)
    }

    /// Settles the pending proposal once its dispute window has elapsed:
    /// `Yes`/`No` resolve the market, `Invalid` voids it (and emits
    /// `CommitteeVoided`). market-core's `void_market` has no `close_time`
    /// guard, but every attestation path requires `now >= close_time` before
    /// any write, so no proposal (and no void) can exist before close.
    ///
    /// #344: a scheduled guardian act freezes finalization like an open
    /// dispute (`DisputeWindowOpen`) until it is executed, dropped or vetoed.
    pub fn finalize_signers(env: Env, market_id: u64) -> Result<AttestedOutcome, Error> {
        Self::assert_not_disputed(&env, market_id)?;
        if env
            .storage()
            .persistent()
            .has(&DataKey::PendingGuardianAct(market_id))
        {
            return Err(Error::DisputeWindowOpen);
        }
        let authority = Self::signer_authority(&env, market_id)?;
        let proposal = Self::load_proposal(&env, market_id).ok_or(Error::NoProposal)?;
        if env.ledger().timestamp() < proposal.proposed_at.saturating_add(authority.dispute_window()) {
            return Err(Error::DisputeWindowOpen);
        }
        if !Self::has_quorum(&env, &authority, market_id, proposal.outcome) {
            return Err(Error::ThresholdNotReached);
        }
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let core = MarketCoreClient::new(&env, &market_core);
        let now = env.ledger().timestamp();
        match proposal.outcome.to_market() {
            Some(outcome) => core_call(core.try_resolve(&market_id, &to_core_outcome(&outcome)))?,
            None => {
                core_call(core.try_void_market(&market_id))?;
                // #326: for weighted-key markets `invalid_count` reports the
                // Invalid *weight* of the current round, not a signer count.
                let invalid_count = match &authority {
                    SignerAuthority::Weighted(_) => Self::round_weight_v2(
                        &env,
                        market_id,
                        Self::round(&env, market_id),
                        AttestedOutcome::Invalid,
                    ),
                    _ => Self::attestation_count(&env, market_id, AttestedOutcome::Invalid),
                };
                CommitteeVoided {
                    market_id,
                    finalized_at: now,
                    invalid_count,
                }
                .publish(&env);
            }
        }
        Self::set_state(&env, market_id, ResolutionState::Finalized);
        Self::bump_market_entries(&env, market_id, Self::market_close_time(&env, market_id)?);
        ResolutionFinalizedV2 {
            market_id,
            outcome: proposal.outcome,
            finalized_at: now,
        }
        .publish(&env);
        Ok(proposal.outcome)
    }

    /// Challenges the current proposal of a `SignersDisputable` market while
    /// its dispute window is still open (strictly before `proposed_at +
    /// dispute_window`, the instant `finalize_signers` becomes callable). The
    /// disputer escrows `dispute_bond` of the collateral token, which freezes
    /// finalization until the escalation authority rules or
    /// `escalation_timeout` lapses. `alternative` is the outcome the disputer
    /// claims is correct (`None`: the market is invalid); it only informs the
    /// ruling and must differ from the proposal (so `None` is rejected for an
    /// `Invalid` proposal). The disputer may also be a proposing signer.
    pub fn dispute(
        env: Env,
        market_id: u64,
        disputer: Address,
        alternative: Option<Outcome>,
    ) -> Result<(), Error> {
        disputer.require_auth();
        let config: DisputableSignerConfig = Self::load(&env, DataKey::Disputable(market_id))?;
        Self::assert_not_disputed(&env, market_id)?;
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let proposal = Self::load_proposal(&env, market_id).ok_or(Error::NoProposal)?;
        let now = env.ledger().timestamp();
        if now >= proposal.proposed_at.saturating_add(config.dispute_window) {
            return Err(Error::DisputeWindowClosed);
        }
        let claimed = alternative
            .as_ref()
            .map_or(AttestedOutcome::Invalid, AttestedOutcome::from_market);
        if claimed == proposal.outcome {
            return Err(Error::InvalidConfig);
        }

        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let token =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_config())?.collateral;
        token::Client::new(&env, &token).transfer(
            &disputer,
            env.current_contract_address(),
            &config.dispute_bond,
        );
        Self::persist(
            &env,
            &DataKey::Dispute(market_id),
            &Dispute {
                disputer: disputer.clone(),
                bond: config.dispute_bond,
                token,
                opened_at: now,
                payee: None,
            },
        );
        Self::set_state(&env, market_id, ResolutionState::Disputed);
        Disputed {
            market_id,
            disputer,
            bond: config.dispute_bond,
            alternative,
        }
        .publish(&env);
        Ok(())
    }

    /// Guardian escalation: the market's guardian (#344: not the admin, see
    /// `market_guardian`) rules on an open dispute. A committee guardian uses
    /// `settle_dispute_v2`. On a market at or above the veto threshold the
    /// ruling is scheduled and applied by `execute_guardian_act`.
    pub fn settle_dispute(env: Env, market_id: u64, verdict: Verdict) -> Result<(), Error> {
        Self::settle_dispute_impl(&env, market_id, verdict, None)
    }

    /// #344: [`Self::settle_dispute`] for any guardian.
    pub fn settle_dispute_v2(
        env: Env,
        market_id: u64,
        verdict: Verdict,
        signers: Vec<Address>,
    ) -> Result<(), Error> {
        Self::settle_dispute_impl(&env, market_id, verdict, Some(&signers))
    }

    /// Committee escalation: each member votes once; the first verdict to
    /// gather `k` votes settles the dispute.
    pub fn escalation_attest(
        env: Env,
        market_id: u64,
        member: Address,
        verdict: Verdict,
    ) -> Result<(), Error> {
        member.require_auth();
        let config: DisputableSignerConfig = Self::load(&env, DataKey::Disputable(market_id))?;
        let Escalation::Committee(members, k) = config.escalation else {
            return Err(Error::WrongMode);
        };
        if !Self::contains(&members, &member) {
            return Err(Error::NotSigner);
        }
        Self::open_dispute(&env, market_id)?;
        let vote = DataKey::EscalationVote(market_id, member);
        if env.storage().persistent().has(&vote) {
            return Err(Error::AlreadyAttested);
        }
        Self::persist(&env, &vote, &true);
        let count_key = DataKey::EscalationCount(market_id, verdict);
        let count = env.storage().persistent().get(&count_key).unwrap_or(0u32) + 1;
        Self::persist(&env, &count_key, &count);
        if count >= k {
            Self::apply_verdict(&env, market_id, verdict)?;
        }
        Ok(())
    }

    /// Permissionless fallback when the escalation authority never rules:
    /// `escalation_timeout` after the dispute opened, the bond is refunded and
    /// the market is voided, so neither side wins by default.
    ///
    /// #344: refused (`GuardianActPending`) while a guardian ruling or void is
    /// scheduled, so a ruling decided in time is not pre-empted by its own
    /// delay. The freeze lasts at most `MAX_GUARDIAN_DELAY` before anyone can
    /// execute or drop the act.
    pub fn expire_dispute(env: Env, market_id: u64) -> Result<(), Error> {
        let config: DisputableSignerConfig = Self::load(&env, DataKey::Disputable(market_id))?;
        let dispute = Self::open_dispute(&env, market_id)?;
        Self::assert_no_guardian_act(&env, market_id)?;
        if env.ledger().timestamp() < dispute.opened_at.saturating_add(config.escalation_timeout) {
            return Err(Error::DeadlineNotReached);
        }
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        core_call(MarketCoreClient::new(&env, &market_core).try_void_market(&market_id))?;
        Self::refund_open_dispute(&env, market_id);
        Self::set_state(&env, market_id, ResolutionState::Finalized);
        DisputeSettled {
            market_id,
            verdict: Verdict::Invalid,
            disputer_won: false,
            payout: dispute.bond,
        }
        .publish(&env);
        Ok(())
    }

    /// Pays a settled dispute's bond to its payee (the disputer, or the
    /// market-core treasury when the proposal was upheld). Permissionless.
    pub fn claim_dispute_bond(env: Env, market_id: u64) -> Result<(), Error> {
        let key = DataKey::Dispute(market_id);
        let dispute: Dispute = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::NoDispute)?;
        let payee = dispute.payee.ok_or(Error::DisputeActive)?;
        env.storage().persistent().remove(&key);
        token::Client::new(&env, &dispute.token).transfer(
            &env.current_contract_address(),
            &payee,
            &dispute.bond,
        );
        Ok(())
    }

    /// #149: records the token that resolution bounties are escrowed in. It
    /// must be market-core's collateral token, so bounties and market
    /// collateral share one asset. Because the only accepted value is the
    /// collateral address, this setter cannot repoint existing escrow at a
    /// different token, and no entrypoint lets an admin withdraw escrow.
    pub fn set_bounty_token(env: Env, token: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let collateral = MarketCoreClient::new(&env, &market_core)
            .get_config()
            .collateral;
        if token != collateral {
            return Err(Error::InvalidConfig);
        }
        env.storage().instance().set(&DataKey::BountyToken, &token);
        ttl::bump_instance(&env);
        Ok(())
    }

    /// #149: escrows `amount` of the bounty token for `market_id`. Anyone may
    /// fund a market before its `close_time`. An escrow has a single funder
    /// (refunds go back to it), so a top-up must come from that same address.
    pub fn fund_bounty(
        env: Env,
        funder: Address,
        market_id: u64,
        amount: i128,
    ) -> Result<(), Error> {
        funder.require_auth();
        if amount <= 0 {
            return Err(Error::InvalidBounty);
        }
        let token = Self::bounty_token(&env)?;
        let market_core: Address = Self::instance_get(&env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        if env.ledger().timestamp() >= market.close_time {
            return Err(Error::BountyFundingClosed);
        }
        if Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let key = DataKey::Bounty(market_id);
        let total = match env.storage().persistent().get::<_, BountyEscrow>(&key) {
            Some(escrow) => {
                if escrow.funder != funder {
                    return Err(Error::BountyFunderMismatch);
                }
                escrow
                    .amount
                    .checked_add(amount)
                    .ok_or(Error::InvalidBounty)?
            }
            None => amount,
        };
        token::Client::new(&env, &token).transfer(
            &funder,
            env.current_contract_address(),
            &amount,
        );
        env.storage().persistent().set(
            &key,
            &BountyEscrow {
                amount: total,
                funder: funder.clone(),
                paid: false,
            },
        );
        ttl::bump_persistent(&env, &key, ttl::market_target(&env, market.close_time));
        BountyFunded {
            market_id,
            funder,
            amount,
            total,
        }
        .publish(&env);
        Ok(())
    }

    /// #149: [`Resolver::resolve_price`] that pays the market's bounty to
    /// `caller`. The payout happens in the same invocation that makes the
    /// market final, so a call that fails also pays nothing.
    pub fn resolve_price_for(env: Env, caller: Address, market_id: u64) -> Result<Outcome, Error> {
        caller.require_auth();
        let outcome = Self::resolve_price(env.clone(), market_id)?;
        Self::pay_finalizer(&env, market_id, &caller)?;
        Ok(outcome)
    }

    /// #149: [`Resolver::finalize_signers`] that pays the market's bounty to
    /// `caller`, with the same single-invocation guarantee as
    /// [`Resolver::resolve_price_for`].
    pub fn finalize_signers_for(
        env: Env,
        caller: Address,
        market_id: u64,
    ) -> Result<AttestedOutcome, Error> {
        caller.require_auth();
        let outcome = Self::finalize_signers(env.clone(), market_id)?;
        Self::pay_finalizer(&env, market_id, &caller)?;
        Ok(outcome)
    }

    /// #149: returns an unpaid escrow to its funder once the market is final.
    /// This covers a market finalized through `resolve_price` or
    /// `finalize_signers` rather than their `_for` variants, which would
    /// otherwise leave the escrow stranded. Returns the amount refunded.
    pub fn reclaim_bounty(env: Env, funder: Address, market_id: u64) -> Result<i128, Error> {
        funder.require_auth();
        if !Self::resolution_state(&env, market_id).is_terminal() {
            return Err(Error::BountyNotFinal);
        }
        let escrow: BountyEscrow = env
            .storage()
            .persistent()
            .get(&DataKey::Bounty(market_id))
            .ok_or(Error::NoBounty)?;
        if escrow.funder != funder {
            return Err(Error::BountyFunderMismatch);
        }
        let amount = Self::release_bounty(&env, market_id, &funder)?;
        if amount > 0 {
            BountyRefunded {
                market_id,
                funder,
                amount,
            }
            .publish(&env);
        }
        Ok(amount)
    }

    /// Pure view: no TTL extensions. The instance and the market's entries
    /// are kept alive by the mutating entrypoints above, so a view-only
    /// simulation stays read-only.
    pub fn state(env: Env, market_id: u64) -> ResolutionState {
        Self::resolution_state(&env, market_id)
    }

    /// Which kind of rule `market_id` has revealed (`SpecKind::None` before any
    /// reveal). Existence checks only (`has`), so the read footprint stays
    /// minimal; a missing or archived entry reads as `None`, it never panics.
    /// Needed because `state()` stays `Unconfigured` for a revealed price or
    /// signer market (#273).
    pub fn spec_kind(env: Env, market_id: u64) -> SpecKind {
        let storage = env.storage().persistent();
        if storage.has(&DataKey::Price(market_id)) {
            SpecKind::Price
        } else if storage.has(&DataKey::PriceScaled(market_id)) {
            SpecKind::ScaledPrice
        } else if storage.has(&DataKey::PriceTwap(market_id)) {
            SpecKind::Twap
        } else if storage.has(&DataKey::Signers(market_id)) {
            SpecKind::Signers
        } else if storage.has(&DataKey::Disputable(market_id)) {
            SpecKind::Disputable
        } else if storage.has(&DataKey::WeightedKeys(market_id)) {
            SpecKind::WeightedKeys
        } else if storage.has(&DataKey::CommitteeSpec(market_id)) {
            SpecKind::Committee
        } else if storage.has(&DataKey::Hybrid(market_id)) {
            SpecKind::Hybrid
        } else if storage.has(&DataKey::HybridV2(market_id)) {
            SpecKind::HybridV2
        } else {
            SpecKind::None
        }
    }

    /// The spec kind, resolution state, deadline and proposal flag in one read:
    /// one cross-contract call from the treasury instead of four. Reads
    /// market-core's `close_time` once. A pure view: it does not extend any TTL
    /// (so a simulation stays read-only), unlike `instance_get`.
    pub fn trade_status(env: Env, market_id: u64) -> Result<TradeStatus, Error> {
        let market_core: Address = env
            .storage()
            .instance()
            .get(&DataKey::MarketCore)
            .ok_or(Error::NotInitialized)?;
        let market =
            core_call(MarketCoreClient::new(&env, &market_core).try_get_market(&market_id))?;
        Ok(TradeStatus {
            spec: Self::spec_kind(env.clone(), market_id),
            state: Self::resolution_state(&env, market_id),
            close_time: market.close_time,
            deadline: Self::deadline(&market),
            open_proposal: Self::has_proposal(&env, market_id),
        })
    }
}

impl Resolver {
    fn instance_get<V: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
        env: &Env,
        key: DataKey,
    ) -> Result<V, Error> {
        ttl::bump_instance(env);
        env.storage()
            .instance()
            .get(&key)
            .ok_or(Error::NotInitialized)
    }

    fn require_admin(env: &Env) -> Result<(), Error> {
        let admin: Address = Self::instance_get(env, DataKey::Admin)?;
        admin.require_auth();
        Ok(())
    }

    // ----- guardian helpers (#344) ----------------------------------------

    fn stored_guardian(env: &Env) -> Option<GuardianRef> {
        ttl::bump_instance(env);
        env.storage().instance().get(&DataKey::Guardian)
    }

    fn veto_config_internal(env: &Env) -> Option<VetoConfig> {
        env.storage().instance().get(&DataKey::VetoConfig)
    }

    /// The guardian of `market_id`: its reveal-time snapshot, else the global
    /// guardian, else (a resolver upgraded from before #344 that never set
    /// one) the admin.
    fn effective_guardian(env: &Env, market_id: u64) -> Result<GuardianRef, Error> {
        if let Some(g) = env
            .storage()
            .persistent()
            .get::<_, GuardianRef>(&DataKey::MarketGuardian(market_id))
        {
            return Ok(g);
        }
        if let Some(g) = Self::stored_guardian(env) {
            return Ok(g);
        }
        Ok(GuardianRef::Address(Self::instance_get(
            env,
            DataKey::Admin,
        )?))
    }

    /// Authenticates `guardian`. An address signs (`signers` is ignored). A
    /// committee needs `signers`: distinct current members of the committee,
    /// at least its threshold, each of whom signs. `signers = None` (the
    /// pre-#344 entrypoints) only works for an address guardian.
    fn authenticate_guardian(
        env: &Env,
        guardian: &GuardianRef,
        signers: Option<&Vec<Address>>,
    ) -> Result<(), Error> {
        match guardian {
            GuardianRef::Address(a) => {
                a.require_auth();
                Ok(())
            }
            GuardianRef::Committee(id) => {
                let signers = signers.ok_or(Error::GuardianSignersRequired)?;
                let committee = Self::load_committee(env, *id)?;
                if signers.len() > MAX_COMMITTEE {
                    return Err(Error::TooManySignatures);
                }
                for (i, signer) in signers.iter().enumerate() {
                    if !Self::contains(&committee.members, &signer) {
                        return Err(Error::NotSigner);
                    }
                    if signers.iter().take(i).any(|earlier| earlier == signer) {
                        return Err(Error::DuplicateMember);
                    }
                }
                if signers.len() < committee.threshold {
                    return Err(Error::GuardianThresholdNotMet);
                }
                for signer in signers.iter() {
                    signer.require_auth();
                }
                Ok(())
            }
        }
    }

    fn require_guardian(
        env: &Env,
        market_id: u64,
        signers: Option<&Vec<Address>>,
    ) -> Result<(), Error> {
        let guardian = Self::effective_guardian(env, market_id)?;
        Self::authenticate_guardian(env, &guardian, signers)
    }

    /// Snapshots the explicitly set guardian for a market being revealed.
    /// Without a `Guardian` entry (pre-#344 state) nothing is written, so the
    /// market follows the global guardian once one is accepted.
    fn snapshot_guardian(env: &Env, market_id: u64, close_time: u64) {
        if let Some(g) = env
            .storage()
            .instance()
            .get::<_, GuardianRef>(&DataKey::Guardian)
        {
            Self::persist_market(env, &DataKey::MarketGuardian(market_id), &g, close_time);
        }
    }

    fn assert_no_guardian_act(env: &Env, market_id: u64) -> Result<(), Error> {
        if env
            .storage()
            .persistent()
            .has(&DataKey::PendingGuardianAct(market_id))
        {
            return Err(Error::GuardianActPending);
        }
        Ok(())
    }

    /// Removes a pending act and every veto vote cast against it (at most
    /// `MAX_COMMITTEE` members of the pinned veto snapshot).
    fn clear_guardian_act(env: &Env, market_id: u64, act: &PendingGuardianAct) {
        let storage = env.storage().persistent();
        storage.remove(&DataKey::PendingGuardianAct(market_id));
        if let Ok(snapshot) = Self::load_snapshot(env, act.veto_committee_id, act.veto_epoch) {
            for member in snapshot.members.iter() {
                let vote = DataKey::GuardianVeto(market_id, member);
                if storage.has(&vote) {
                    storage.remove(&vote);
                }
            }
        }
    }

    /// Schedules the act when a veto config exists and the market is at or
    /// above its threshold. Returns `true` if it scheduled (the caller then
    /// returns without acting).
    fn maybe_schedule(
        env: &Env,
        market_id: u64,
        market: &market_core::Market,
        kind: GuardianActionKind,
        detail: GuardianActDetail,
        proposed_at: Option<u64>,
        now: u64,
    ) -> Result<bool, Error> {
        let Some(cfg) = Self::veto_config_internal(env) else {
            return Ok(false);
        };
        if market.sets_minted < cfg.threshold_sets {
            return Ok(false);
        }
        let committee = Self::load_committee(env, cfg.committee_id)?;
        let member_key = DataKey::MemberAt(cfg.committee_id, committee.epoch);
        if env.storage().persistent().has(&member_key) {
            env.storage()
                .persistent()
                .extend_ttl(&member_key, BUMP_THRESHOLD, BUMP_TO);
        }
        let eta = now.saturating_add(cfg.delay_secs);
        let act = PendingGuardianAct {
            kind,
            detail,
            proposed_at,
            scheduled_at: now,
            eta,
            sets_minted: market.sets_minted,
            veto_committee_id: cfg.committee_id,
            veto_epoch: committee.epoch,
            vetoes: 0,
        };
        Self::persist_market(
            env,
            &DataKey::PendingGuardianAct(market_id),
            &act,
            market.close_time,
        );
        GuardianActScheduled {
            market_id,
            kind,
            reason: detail.reason(),
            verdict: detail.verdict(),
            eta,
            sets_minted: market.sets_minted,
        }
        .publish(env);
        Ok(true)
    }

    /// The reason predicates of `guardian_void_market`. With `bound`
    /// (execution of a scheduled act), `DisputeUpheld` requires the same
    /// proposal the act was scheduled against, and the dispute window is
    /// judged at `bound.scheduled_at`, so a void decided inside the window
    /// executes after it. Grace periods only lengthen with time, so they are
    /// judged at `now` either way.
    fn check_void(
        env: &Env,
        market_id: u64,
        market: &market_core::Market,
        reason: GuardianReason,
        now: u64,
        bound: Option<&ActBound>,
    ) -> Result<(), Error> {
        if Self::resolution_state(env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        if reason != GuardianReason::DisputeUpheld && now < market.close_time {
            return Err(Error::GuardianNotAllowed);
        }
        match reason {
            GuardianReason::UnrevealedSpec => {
                if Self::expiry_mode(env, market_id) != ExpiryMode::Unrevealed {
                    return Err(Error::GuardianNotAllowed);
                }
                if now < market.close_time.saturating_add(REVEAL_GRACE_SECS) {
                    return Err(Error::GuardianNotAllowed);
                }
            }
            GuardianReason::OracleUnavailable => {
                if now < market.close_time.saturating_add(ORACLE_GRACE_SECS) {
                    return Err(Error::GuardianNotAllowed);
                }
                match Self::committed_price_outcome(env, market_id, market.close_time) {
                    // A feed that traps, has no acceptable record, or reports
                    // a price the resolver must not settle on (`InvalidPrice`,
                    // issue #26) is feed-unusable and permits the void.
                    Err(Error::PriceUnavailable | Error::StalePrice | Error::InvalidPrice) => {}
                    _ => return Err(Error::GuardianNotAllowed),
                }
            }
            GuardianReason::SignersStalled => {
                let storage = env.storage().persistent();
                let is_signer_mode = storage.has(&DataKey::Signers(market_id))
                    || storage.has(&DataKey::Disputable(market_id))
                    || storage.has(&DataKey::WeightedKeys(market_id))
                    || storage.has(&DataKey::CommitteeSpec(market_id))
                    || (storage.has(&DataKey::Hybrid(market_id))
                        && Self::resolution_state(env, market_id)
                            == ResolutionState::HybridFallbackOpen);
                if !is_signer_mode || Self::has_proposal(env, market_id) {
                    return Err(Error::GuardianNotAllowed);
                }
                if now < market.close_time.saturating_add(SIGNER_GRACE_SECS) {
                    return Err(Error::GuardianNotAllowed);
                }
            }
            GuardianReason::DisputeUpheld => {
                let Some(proposal) = Self::load_proposal(env, market_id) else {
                    return Err(Error::GuardianNotAllowed);
                };
                let authority = Self::signer_authority(env, market_id)?;
                let decided_at = Self::bound_decision_time(&proposal, now, bound)?;
                if decided_at
                    >= proposal
                        .proposed_at
                        .saturating_add(authority.dispute_window())
                {
                    return Err(Error::GuardianNotAllowed);
                }
            }
        }
        Ok(())
    }

    /// When the window test of a scheduled act is judged: `now` for an
    /// immediate act; the scheduling time for a scheduled one, provided the
    /// proposal is still the one it was scheduled against.
    fn bound_decision_time(
        proposal: &SignerProposalV2,
        now: u64,
        bound: Option<&ActBound>,
    ) -> Result<u64, Error> {
        match bound {
            None => Ok(now),
            Some(b) => {
                if b.proposed_at != Some(proposal.proposed_at) {
                    return Err(Error::GuardianNotAllowed);
                }
                Ok(b.scheduled_at)
            }
        }
    }

    /// The predicates of `cancel_proposal` (reason already checked). Returns
    /// the proposal's `proposed_at`.
    fn check_cancel(
        env: &Env,
        market_id: u64,
        now: u64,
        bound: Option<&ActBound>,
    ) -> Result<u64, Error> {
        Self::assert_not_disputed(env, market_id)?;
        let Some(proposal) = Self::load_proposal(env, market_id) else {
            return Err(Error::NoProposal);
        };
        let dispute_window = Self::signer_authority(env, market_id)?.dispute_window();
        let decided_at = Self::bound_decision_time(&proposal, now, bound)?;
        if decided_at >= proposal.proposed_at.saturating_add(dispute_window) {
            return Err(Error::DisputeWindowClosed);
        }
        let cancels: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::Cancels(market_id))
            .unwrap_or(0);
        if cancels >= MAX_CANCELS_PER_MARKET {
            return Err(Error::TooManyCancels);
        }
        Ok(proposal.proposed_at)
    }

    /// The predicates of `settle_dispute`: a `SignersDisputable` market with
    /// guardian escalation and an open dispute.
    fn check_settle(env: &Env, market_id: u64) -> Result<(), Error> {
        let config: DisputableSignerConfig = Self::load(env, DataKey::Disputable(market_id))?;
        if config.escalation != Escalation::Guardian {
            return Err(Error::WrongMode);
        }
        Self::open_dispute(env, market_id)?;
        Ok(())
    }

    fn do_cancel(env: &Env, market_id: u64, close_time: u64, now: u64) -> Result<(), Error> {
        let cancel_key = DataKey::Cancels(market_id);
        let cancels: u32 = env.storage().persistent().get(&cancel_key).unwrap_or(0);
        Self::persist(env, &cancel_key, &(cancels + 1));
        Self::remove_proposal(env, market_id);
        // #286: bump round for every signer mode, not just weighted-key markets.
        // This allows signers to re-attest after a cancel, fixing the stranded-quorum bug.
        let next_round = Self::round(env, market_id) + 1;
        Self::persist(env, &DataKey::Round(market_id), &next_round);
        Self::bump_market_entries(env, market_id, close_time);
        GuardianAction {
            market_id,
            action: GuardianActionKind::CancelProposal,
            reason: GuardianReason::DisputeUpheld,
            at: now,
        }
        .publish(env);
        Ok(())
    }

    fn do_void(
        env: &Env,
        market_id: u64,
        market: &market_core::Market,
        reason: GuardianReason,
        now: u64,
    ) -> Result<(), Error> {
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        core_call(MarketCoreClient::new(env, &market_core).try_void_market(&market_id))?;
        Self::refund_open_dispute(env, market_id);
        Self::set_state(env, market_id, ResolutionState::Finalized);
        // #149: a voided market pays no bounty; the escrow goes back to its funder.
        Self::refund_bounty(env, market_id)?;
        Self::bump_market_entries(env, market_id, market.close_time);
        GuardianAction {
            market_id,
            action: GuardianActionKind::Void,
            reason,
            at: now,
        }
        .publish(env);
        Ok(())
    }

    fn cancel_proposal_impl(
        env: &Env,
        market_id: u64,
        reason: GuardianReason,
        signers: Option<&Vec<Address>>,
    ) -> Result<(), Error> {
        Self::require_guardian(env, market_id, signers)?;
        if reason != GuardianReason::DisputeUpheld {
            return Err(Error::GuardianNotAllowed);
        }
        Self::assert_no_guardian_act(env, market_id)?;
        let now = env.ledger().timestamp();
        let proposed_at = Self::check_cancel(env, market_id, now, None)?;
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(env, &market_core).try_get_market(&market_id))?;
        if Self::maybe_schedule(
            env,
            market_id,
            &market,
            GuardianActionKind::CancelProposal,
            GuardianActDetail::Reason(reason),
            Some(proposed_at),
            now,
        )? {
            return Ok(());
        }
        Self::do_cancel(env, market_id, market.close_time, now)
    }

    fn guardian_void_impl(
        env: &Env,
        market_id: u64,
        reason: GuardianReason,
        signers: Option<&Vec<Address>>,
    ) -> Result<(), Error> {
        Self::require_guardian(env, market_id, signers)?;
        if Self::resolution_state(env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        Self::assert_no_guardian_act(env, market_id)?;
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(env, &market_core).try_get_market(&market_id))?;
        let now = env.ledger().timestamp();
        Self::check_void(env, market_id, &market, reason, now, None)?;
        let proposed_at = match reason {
            GuardianReason::DisputeUpheld => {
                Self::load_proposal(env, market_id).map(|p| p.proposed_at)
            }
            _ => None,
        };
        if Self::maybe_schedule(
            env,
            market_id,
            &market,
            GuardianActionKind::Void,
            GuardianActDetail::Reason(reason),
            proposed_at,
            now,
        )? {
            return Ok(());
        }
        Self::do_void(env, market_id, &market, reason, now)
    }

    fn settle_dispute_impl(
        env: &Env,
        market_id: u64,
        verdict: Verdict,
        signers: Option<&Vec<Address>>,
    ) -> Result<(), Error> {
        // Authenticate first, like the other guardian entrypoints, so the
        // signer tree is the same whatever the market's configuration.
        Self::require_guardian(env, market_id, signers)?;
        let config: DisputableSignerConfig = Self::load(env, DataKey::Disputable(market_id))?;
        if config.escalation != Escalation::Guardian {
            return Err(Error::WrongMode);
        }
        Self::assert_no_guardian_act(env, market_id)?;
        Self::open_dispute(env, market_id)?;
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(env, &market_core).try_get_market(&market_id))?;
        let now = env.ledger().timestamp();
        if Self::maybe_schedule(
            env,
            market_id,
            &market,
            GuardianActionKind::SettleDispute,
            GuardianActDetail::Verdict(verdict),
            None,
            now,
        )? {
            return Ok(());
        }
        Self::apply_verdict(env, market_id, verdict)
    }

    fn load_pending(env: &Env) -> Option<PendingAdmin> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    fn load<V: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
        env: &Env,
        key: DataKey,
    ) -> Result<V, Error> {
        env.storage()
            .persistent()
            .get(&key)
            .ok_or(Error::MarketNotConfigured)
    }

    fn resolution_state(env: &Env, market_id: u64) -> ResolutionState {
        env.storage()
            .persistent()
            .get(&DataKey::State(market_id))
            .unwrap_or(ResolutionState::Unconfigured)
    }

    /// Writes the per-market state and extends its TTL to the market's
    /// close-time-aware target. An archived entry is not lost (it must be
    /// restored before any transaction can touch it), but keeping terminal
    /// state live spares every later call the restore.
    fn set_state(env: &Env, market_id: u64, state: ResolutionState) {
        let key = DataKey::State(market_id);
        env.storage().persistent().set(&key, &state);
        if let Ok(close_time) = Self::market_close_time(env, market_id) {
            let target = ttl::market_target(env, close_time);
            ttl::bump_persistent(env, &key, target);
        }
    }

    /// #149: the bounty token, set by `set_bounty_token`.
    fn bounty_token(env: &Env) -> Result<Address, Error> {
        ttl::bump_instance(env);
        env.storage()
            .instance()
            .get(&DataKey::BountyToken)
            .ok_or(Error::BountyTokenNotSet)
    }

    /// #149: moves an unpaid escrow to `to` and marks it paid. The mark is
    /// written before the transfer (effects before interactions). Returns the
    /// amount moved, which is zero when there is no unpaid escrow.
    fn release_bounty(env: &Env, market_id: u64, to: &Address) -> Result<i128, Error> {
        let key = DataKey::Bounty(market_id);
        let Some(mut escrow) = env.storage().persistent().get::<_, BountyEscrow>(&key) else {
            return Ok(0);
        };
        if escrow.paid || escrow.amount <= 0 {
            return Ok(0);
        }
        let token = Self::bounty_token(env)?;
        let amount = escrow.amount;
        escrow.paid = true;
        env.storage().persistent().set(&key, &escrow);
        token::Client::new(env, &token).transfer(&env.current_contract_address(), to, &amount);
        Ok(amount)
    }

    /// #149: pays the bounty to the caller whose successful resolution made the
    /// market final. A non-terminal market pays nothing, though a successful
    /// resolution always leaves it terminal.
    fn pay_finalizer(env: &Env, market_id: u64, caller: &Address) -> Result<(), Error> {
        if !Self::resolution_state(env, market_id).is_terminal() {
            return Ok(());
        }
        let amount = Self::release_bounty(env, market_id, caller)?;
        if amount > 0 {
            BountyPaid {
                market_id,
                caller: caller.clone(),
                amount,
            }
            .publish(env);
        }
        Ok(())
    }

    /// #149: refunds an unpaid escrow to its funder, used when a market is voided.
    fn refund_bounty(env: &Env, market_id: u64) -> Result<(), Error> {
        let Some(escrow) = env
            .storage()
            .persistent()
            .get::<_, BountyEscrow>(&DataKey::Bounty(market_id))
        else {
            return Ok(());
        };
        let amount = Self::release_bounty(env, market_id, &escrow.funder)?;
        if amount > 0 {
            BountyRefunded {
                market_id,
                funder: escrow.funder,
                amount,
            }
            .publish(env);
        }
        Ok(())
    }

    fn deadline(market: &market_core::Market) -> u64 {
        market.close_time.saturating_add(RESOLUTION_GRACE_SECS)
    }

    fn expiry_mode(env: &Env, market_id: u64) -> ExpiryMode {
        let storage = env.storage().persistent();
        if storage.has(&DataKey::Price(market_id))
            || storage.has(&DataKey::PriceScaled(market_id))
            || storage.has(&DataKey::PriceTwap(market_id))
            || (storage.has(&DataKey::Hybrid(market_id))
                && Self::resolution_state(env, market_id) != ResolutionState::HybridFallbackOpen)
        {
            ExpiryMode::Price
        } else if storage.has(&DataKey::Signers(market_id))
            || storage.has(&DataKey::Disputable(market_id))
            || storage.has(&DataKey::WeightedKeys(market_id))
            || storage.has(&DataKey::CommitteeSpec(market_id))
            || (storage.has(&DataKey::Hybrid(market_id))
                && Self::resolution_state(env, market_id) == ResolutionState::HybridFallbackOpen)
        {
            ExpiryMode::Signers
        } else {
            ExpiryMode::Unrevealed
        }
    }

    fn assert_not_disputed(env: &Env, market_id: u64) -> Result<(), Error> {
        if Self::resolution_state(env, market_id) == ResolutionState::Disputed {
            return Err(Error::DisputeActive);
        }
        Ok(())
    }

    /// The dispute of `market_id` if it is still waiting for a ruling.
    fn open_dispute(env: &Env, market_id: u64) -> Result<Dispute, Error> {
        let dispute: Dispute = env
            .storage()
            .persistent()
            .get(&DataKey::Dispute(market_id))
            .ok_or(Error::NoDispute)?;
        if dispute.payee.is_some() {
            return Err(Error::AlreadyFinalized);
        }
        Ok(dispute)
    }

    /// Marks an open dispute's bond as refundable to its disputer (a no-op if
    /// there is none). The funds move on `claim_dispute_bond`.
    fn refund_open_dispute(env: &Env, market_id: u64) {
        if let Ok(mut dispute) = Self::open_dispute(env, market_id) {
            dispute.payee = Some(dispute.disputer.clone());
            Self::persist(env, &DataKey::Dispute(market_id), &dispute);
        }
    }

    /// Executes the escalation authority's ruling: finalizes the market in
    /// market-core and assigns the bond. Upholding the proposal forfeits the
    /// bond to the treasury; any other ruling returns it to the disputer.
    fn apply_verdict(env: &Env, market_id: u64, verdict: Verdict) -> Result<(), Error> {
        let mut dispute = Self::open_dispute(env, market_id)?;
        let proposal = Self::load_proposal(env, market_id).ok_or(Error::MarketNotConfigured)?;
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let core = MarketCoreClient::new(env, &market_core);

        let upheld = proposal.outcome
            == match verdict {
                Verdict::Yes => AttestedOutcome::Yes,
                Verdict::No => AttestedOutcome::No,
                Verdict::Invalid => AttestedOutcome::Invalid,
            };
        match verdict {
            Verdict::Yes => core_call(core.try_resolve(&market_id, &market_core::Outcome::Yes))?,
            Verdict::No => core_call(core.try_resolve(&market_id, &market_core::Outcome::No))?,
            Verdict::Invalid => core_call(core.try_void_market(&market_id))?,
        }
        dispute.payee = Some(if upheld {
            core_call(core.try_get_config())?.treasury
        } else {
            dispute.disputer.clone()
        });
        Self::persist(env, &DataKey::Dispute(market_id), &dispute);
        Self::set_state(env, market_id, ResolutionState::Finalized);
        DisputeSettled {
            market_id,
            verdict,
            disputer_won: !upheld,
            payout: dispute.bond,
        }
        .publish(env);
        Ok(())
    }

    // ----- legacy_reads: V2 keys with fallback to pre-`AttestedOutcome` keys --
    //
    // A redeployed resolver never has legacy entries; these helpers only
    // matter if the contract is upgraded in place (ADR 0003, option B). Reads
    // combine both key generations; every write goes to the V2 key and
    // deletes the matching legacy key in the same invocation, so nothing is
    // ever counted twice.

    /// Attestations for `outcome`: `CountV2` plus any legacy `Count` (Yes/No
    /// only; `Invalid` has no legacy key).
    fn attestation_count(env: &Env, market_id: u64, outcome: AttestedOutcome) -> u32 {
        let storage = env.storage().persistent();
        let current: u32 = storage
            .get(&DataKey::CountV2(market_id, outcome))
            .unwrap_or(0);
        let legacy: u32 = outcome
            .to_market()
            .and_then(|o| storage.get(&DataKey::Count(market_id, o)))
            .unwrap_or(0);
        current + legacy
    }

    /// Stores `count` under `CountV2` and drops the legacy `Count`, whose value
    /// `count` already includes (it came from `attestation_count`).
    fn save_attestation_count(env: &Env, market_id: u64, outcome: AttestedOutcome, count: u32) {
        Self::persist(env, &DataKey::CountV2(market_id, outcome), &count);
        if let Some(o) = outcome.to_market() {
            env.storage()
                .persistent()
                .remove(&DataKey::Count(market_id, o));
        }
    }

    fn has_attested(env: &Env, market_id: u64, outcome: AttestedOutcome, signer: &Address) -> bool {
        let storage = env.storage().persistent();
        storage.has(&DataKey::AttestationV2(market_id, outcome, signer.clone()))
            || outcome
                .to_market()
                .is_some_and(|o| storage.has(&DataKey::Attestation(market_id, o, signer.clone())))
    }

    fn load_proposal(env: &Env, market_id: u64) -> Option<SignerProposalV2> {
        let storage = env.storage().persistent();
        storage.get(&DataKey::ProposalV2(market_id)).or_else(|| {
            storage
                .get::<_, SignerProposal>(&DataKey::Proposal(market_id))
                .map(|p| SignerProposalV2 {
                    outcome: AttestedOutcome::from_market(&p.outcome),
                    proposed_at: p.proposed_at,
                })
        })
    }

    fn has_proposal(env: &Env, market_id: u64) -> bool {
        let storage = env.storage().persistent();
        storage.has(&DataKey::ProposalV2(market_id)) || storage.has(&DataKey::Proposal(market_id))
    }

    fn remove_proposal(env: &Env, market_id: u64) {
        let storage = env.storage().persistent();
        storage.remove(&DataKey::ProposalV2(market_id));
        storage.remove(&DataKey::Proposal(market_id));
    }

    /// Records `outcome` as the pending proposal (replacing any earlier one,
    /// legacy included) and starts its dispute window now.
    fn propose(env: &Env, market_id: u64, outcome: AttestedOutcome) {
        let proposal = SignerProposalV2 {
            outcome,
            proposed_at: env.ledger().timestamp(),
        };
        Self::remove_proposal(env, market_id);
        Self::persist(env, &DataKey::ProposalV2(market_id), &proposal);
        ResolutionProposedV2 {
            market_id,
            outcome,
            proposed_at: proposal.proposed_at,
        }
        .publish(env);
    }

    fn signer_authority(env: &Env, market_id: u64) -> Result<SignerAuthority, Error> {
        let storage = env.storage().persistent();
        if let Some(cfg) = storage.get(&DataKey::Signers(market_id)) {
            return Ok(SignerAuthority::Signers(cfg));
        }
        if let Some(cfg) = storage.get(&DataKey::Disputable(market_id)) {
            return Ok(SignerAuthority::Disputable(cfg));
        }
        if let Some(cfg) = storage.get(&DataKey::WeightedKeys(market_id)) {
            return Ok(SignerAuthority::Weighted(cfg));
        }
        if let Some(ref_spec) = storage.get::<_, CommitteeRef>(&DataKey::CommitteeSpec(market_id)) {
            // #297: use the pinned epoch snapshot, or compute the would-be pin
            // without writing, so views stay read-only before the first attestation.
            let close_time = Self::market_close_time(env, market_id)?;
            let snapshot = Self::committee_snapshot(env, market_id, &ref_spec, close_time)?;
            return Ok(SignerAuthority::Committee(ref_spec, snapshot));
        }
        if let Some(cfg) = storage.get::<_, HybridConfig>(&DataKey::Hybrid(market_id)) {
            return Ok(SignerAuthority::Hybrid(cfg));
        }
        if let Some(cfg) = storage.get::<_, HybridConfigV2>(&DataKey::HybridV2(market_id)) {
            let snapshot = if let FallbackAuthority::Committee(ref ref_spec) = cfg.fallback {
                let close_time = Self::market_close_time(env, market_id)?;
                Some(Self::committee_snapshot(env, market_id, ref_spec, close_time)?)
            } else {
                None
            };
            return Ok(SignerAuthority::HybridV2(cfg, snapshot));
        }
        Err(Error::MarketNotConfigured)
    }

    /// Whether `outcome` currently has enough attestations / signature weight
    /// (in the current round) to be finalized.
    fn has_quorum(
        env: &Env,
        authority: &SignerAuthority,
        market_id: u64,
        outcome: AttestedOutcome,
    ) -> bool {
        match authority {
            SignerAuthority::Signers(SignerConfig { threshold, .. })
            | SignerAuthority::Disputable(DisputableSignerConfig { threshold, .. }) => {
                Self::attestation_count(env, market_id, outcome) >= *threshold
            }
            // #326: v2 signatures can carry `Invalid`; the weight sums v1 and
            // v2 tallies of the current round.
            SignerAuthority::Weighted(cfg) => {
                let round = Self::round(env, market_id);
                Self::round_weight_v2(env, market_id, round, outcome) >= cfg.weight_threshold
            }
            SignerAuthority::Committee(ref_spec, snapshot) => {
                // #297: quorum is counted against the pinned epoch's snapshot
                // only. Rotations after close have no effect.
                let _ = ref_spec;
                let mut votes: u32 = 0;
                for member in snapshot.members.iter() {
                    if Self::has_attested(env, market_id, outcome, &member) {
                        votes += 1;
                    }
                }
                votes >= snapshot.threshold
            }
            SignerAuthority::Hybrid(cfg) => {
                Self::attestation_count(env, market_id, outcome) >= cfg.fallback.threshold
            }
            SignerAuthority::HybridV2(cfg, snapshot) => match &cfg.fallback {
                FallbackAuthority::Signers(s) => {
                    Self::attestation_count(env, market_id, outcome) >= s.threshold
                }
                FallbackAuthority::WeightedKeys(w) => {
                    let round = Self::round(env, market_id);
                    Self::round_weight_v2(env, market_id, round, outcome) >= w.weight_threshold
                }
                FallbackAuthority::Committee(ref_spec) => {
                    let _ = ref_spec;
                    if let Some(snap) = snapshot {
                        let mut votes: u32 = 0;
                        for member in snap.members.iter() {
                            if Self::has_attested(env, market_id, outcome, &member) {
                                votes += 1;
                            }
                        }
                        votes >= snap.threshold
                    } else {
                        false
                    }
                }
            },
        }
    }

    /// A proposal exists whose outcome still has quorum, so `finalize_signers`
    /// will succeed once the dispute window elapses.
    fn has_valid_proposal(env: &Env, market_id: u64) -> Result<bool, Error> {
        let Some(proposal) = Self::load_proposal(env, market_id) else {
            return Ok(false);
        };
        let authority = Self::signer_authority(env, market_id)?;
        Ok(Self::has_quorum(
            env,
            &authority,
            market_id,
            proposal.outcome,
        ))
    }

    /// Sets a persistent entry and extends its TTL.
    fn persist<V: soroban_sdk::IntoVal<Env, soroban_sdk::Val>>(
        env: &Env,
        key: &DataKey,
        value: &V,
    ) {
        env.storage().persistent().set(key, value);
        env.storage()
            .persistent()
            .extend_ttl(key, BUMP_THRESHOLD, BUMP_TO);
    }

    fn round(env: &Env, market_id: u64) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::Round(market_id))
            .unwrap_or(0)
    }

    fn round_weight(env: &Env, market_id: u64, round: u32, outcome: &Outcome) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::Weight(market_id, round, outcome.clone()))
            .unwrap_or(0)
    }

    /// #326: weight for `outcome` in `round` across both message versions:
    /// `WeightV2`, plus the legacy v1 `Weight` for Yes/No.
    fn round_weight_v2(env: &Env, market_id: u64, round: u32, outcome: AttestedOutcome) -> u32 {
        let v2: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::WeightV2(market_id, round, outcome))
            .unwrap_or(0);
        let v1 = outcome
            .to_market()
            .map(|o| Self::round_weight(env, market_id, round, &o))
            .unwrap_or(0);
        v2.saturating_add(v1)
    }

    /// #326: whether `pubkey` already signed anything in `round`, through
    /// either message version.
    fn has_signed(env: &Env, market_id: u64, round: u32, pubkey: &BytesN<32>) -> bool {
        let storage = env.storage().persistent();
        storage.has(&DataKey::SigSeen(market_id, round, pubkey.clone()))
            || storage.has(&DataKey::SigSeenV2(market_id, round, pubkey.clone()))
    }

    fn weight_of(config: &WeightedKeyConfig, pubkey: &BytesN<32>) -> Option<u32> {
        config
            .signers
            .iter()
            .find(|key| key.pubkey == *pubkey)
            .map(|key| key.weight)
    }

    /// The exact bytes weighted-key signers sign (never hashed first, so any
    /// Ed25519 library can reproduce it):
    fn attestation_message(
        env: &Env,
        market_id: u64,
        round: u32,
        outcome: &Outcome,
        resolution_hash: &BytesN<32>,
    ) -> Bytes {
        let mut message = Bytes::from_slice(env, ATTEST_DOMAIN);
        message.append(&env.ledger().network_id().into());
        message.append(&env.current_contract_address().to_xdr(env));
        message.extend_from_array(&market_id.to_be_bytes());
        message.extend_from_array(&round.to_be_bytes());
        message.push_back(match outcome {
            Outcome::Yes => 0,
            Outcome::No => 1,
        });
        message.append(&resolution_hash.clone().into());
        message
    }

    /// The v2 attestation message (issue #326), signed raw like v1:
    ///
    /// ```text
    /// "oracledesk-attest-v2" || 0x02 || network_id[32] || XDR(resolver Address)
    ///   || market_id u64 BE || round u32 BE || outcome u8 {0=Yes,1=No,2=Invalid}
    ///   || resolution_hash[32]
    /// ```
    ///
    /// The v1 layout (`attestation_message`) is unchanged byte for byte.
    fn attestation_message_v2(
        env: &Env,
        market_id: u64,
        round: u32,
        outcome: &AttestedOutcome,
        resolution_hash: &BytesN<32>,
    ) -> Bytes {
        let mut message = Bytes::from_slice(env, ATTEST_DOMAIN_V2);
        message.push_back(ATTEST_VERSION_V2);
        message.append(&env.ledger().network_id().into());
        message.append(&env.current_contract_address().to_xdr(env));
        message.extend_from_array(&market_id.to_be_bytes());
        message.extend_from_array(&round.to_be_bytes());
        message.push_back(match outcome {
            AttestedOutcome::Yes => 0,
            AttestedOutcome::No => 1,
            AttestedOutcome::Invalid => 2,
        });
        message.append(&resolution_hash.clone().into());
        message
    }

    fn disputable_config_is_valid(cfg: &DisputableSignerConfig) -> bool {
        let committee_ok = match &cfg.escalation {
            Escalation::Guardian => true,
            Escalation::Committee(members, k) => {
                *k != 0
                    && *k <= members.len()
                    && members.iter().enumerate().all(|(index, member)| {
                        !Self::contains(&cfg.signers, &member)
                            && !members.iter().take(index).any(|earlier| earlier == member)
                    })
            }
        };
        committee_ok
            && !cfg.signers.is_empty()
            && cfg.threshold != 0
            && cfg.threshold <= cfg.signers.len()
            && cfg.dispute_window != 0
            && cfg.dispute_bond > 0
            && cfg.escalation_timeout != 0
    }

    fn weighted_config_is_valid(cfg: &WeightedKeyConfig) -> bool {
        let count = cfg.signers.len();
        if count == 0 || count > MAX_WEIGHTED_SIGNERS || cfg.dispute_window == 0 {
            return false;
        }
        let mut total: u32 = 0;
        for (index, key) in cfg.signers.iter().enumerate() {
            let Some(sum) = total.checked_add(key.weight) else {
                return false;
            };
            total = sum;
            let duplicate = cfg
                .signers
                .iter()
                .take(index)
                .any(|earlier| earlier.pubkey == key.pubkey);
            if key.weight == 0 || duplicate {
                return false;
            }
        }
        cfg.weight_threshold != 0 && cfg.weight_threshold <= total
    }

    /// The single rule for whether a feed read may settle a market, shared by
    /// `snapshot_price` and every resolution path (legacy and scaled) so a
    /// snapshot can never pin a price resolution would reject. A non-positive
    /// price is `InvalidPrice` (issue #26): a broken or zeroed feed must never
    /// settle a "below" market YES, and SEP-40 prices are fixed-point values
    /// whose zero or sign flip is never a valid observation.
    fn validate_price(max_staleness: u64, close_time: u64, data: &PriceData) -> Result<(), Error> {
        if data.price <= 0 {
            return Err(Error::InvalidPrice);
        }
        if data.timestamp > close_time || close_time - data.timestamp > max_staleness {
            return Err(Error::StalePrice);
        }
        Ok(())
    }

    /// Applies the committed comparison.
    fn outcome_for(config: &PriceConfig, price: i128) -> Outcome {
        Self::compare_price(&config.direction, price, config.threshold)
    }

    fn compare_price(direction: &PriceDirection, price: i128, threshold: i128) -> Outcome {
        let hit = match direction {
            PriceDirection::Above => price > threshold,
            PriceDirection::AtOrAbove => price >= threshold,
            PriceDirection::Below => price < threshold,
            PriceDirection::AtOrBelow => price <= threshold,
        };
        if hit {
            Outcome::Yes
        } else {
            Outcome::No
        }
    }

    /// `10^k` as `i128`, `None` past `i128::MAX` (`10^38` fits, `10^39` does
    /// not) — the checked scale factor of [`Resolver::rescale`].
    fn pow10_i128(k: u32) -> Option<i128> {
        (0..k).try_fold(1i128, |acc, _| acc.checked_mul(10))
    }

    /// Brings a feed price and a [`ScaledPriceConfig`] threshold to the common
    /// scale `max(feed_decimals, threshold_decimals)` with checked
    /// arithmetic. Any scale factor beyond `i128` capacity is an overflow and
    /// `InvalidPrice` at resolution (registration already rejects
    /// `threshold_decimals > MAX_THRESHOLD_DECIMALS`; a feed claiming absurd
    /// `decimals()` can only fail here).
    fn rescale(
        price: i128,
        price_decimals: u32,
        threshold: i128,
        threshold_decimals: u32,
    ) -> Result<(i128, i128), Error> {
        let target = price_decimals.max(threshold_decimals);
        let (Some(price_factor), Some(threshold_factor)) = (
            Self::pow10_i128(target - price_decimals),
            Self::pow10_i128(target - threshold_decimals),
        ) else {
            return Err(Error::InvalidPrice);
        };
        let price_scaled = price.checked_mul(price_factor).ok_or(Error::InvalidPrice)?;
        let threshold_scaled = threshold
            .checked_mul(threshold_factor)
            .ok_or(Error::InvalidPrice)?;
        Ok((price_scaled, threshold_scaled))
    }

    /// Reads the committed feed on its SEP-40 record grid and validates it.
    /// The lookup timestamp is `close_time` floored to `resolution()`; SEP-40
    /// feeds only store records on that grid, so querying `close_time` raw
    /// would miss every off-boundary close (issue #26). If the aligned record
    /// is missing the lookback walks the grid back in `resolution()` steps
    /// while the next candidate could still satisfy `max_staleness`, capped
    /// at [`MAX_LOOKBACK_RECORDS`] cross-contract calls. A trapping oracle or
    /// a failing `price` call is `PriceUnavailable`, never a host error; a
    /// grid with no acceptable record is `StalePrice`; a `resolution()` of 0
    /// is a broken feed and `InvalidPrice` (it would divide by zero).
    fn read_feed_on_grid(
        env: &Env,
        reflector: &Address,
        asset: &OracleAsset,
        max_staleness: u64,
        close_time: u64,
    ) -> Result<PriceData, Error> {
        let client = ReflectorPriceClient::new(env, reflector);
        let Ok(Ok(resolution)) = client.try_resolution() else {
            return Err(Error::PriceUnavailable);
        };
        if resolution == 0 {
            return Err(Error::InvalidPrice);
        }
        let res = resolution as u64;
        let mut ts = close_time - close_time % res;
        let mut inspected = 1u32;
        loop {
            match client.try_price(asset, &ts) {
                Ok(Ok(Some(data))) => {
                    Self::validate_price(max_staleness, close_time, &data)?;
                    return Ok(data);
                }
                Ok(Ok(None)) => {}
                _ => return Err(Error::PriceUnavailable),
            }
            if ts < res
                || close_time - ts + res > max_staleness
                || inspected >= MAX_LOOKBACK_RECORDS
            {
                return Err(Error::StalePrice);
            }
            ts -= res;
            inspected += 1;
        }
    }

    fn read_feed(env: &Env, config: &PriceConfig, close_time: u64) -> Result<PriceData, Error> {
        Self::read_feed_on_grid(
            env,
            &config.reflector,
            &config.asset,
            config.max_staleness,
            close_time,
        )
    }

    /// The outcome the market's price rule gives, from its stored snapshot
    /// when there is one (re-validated, no oracle call), else from a live
    /// read. The flag reports whether the snapshot was used.
    fn price_outcome(
        env: &Env,
        market_id: u64,
        config: &PriceConfig,
        close_time: u64,
    ) -> Result<(Outcome, PriceData, bool), Error> {
        let key = DataKey::Snapshot(market_id);
        let storage = env.storage().persistent();
        let (data, from_snapshot) = match storage.get::<_, PriceSnapshot>(&key) {
            Some(snapshot) => {
                storage.extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
                Self::validate_price(config.max_staleness, close_time, &snapshot.data)?;
                (snapshot.data, true)
            }
            None => (Self::read_feed(env, config, close_time)?, false),
        };
        Ok((Self::outcome_for(config, data.price), data, from_snapshot))
    }

    /// The price rule of a price or hybrid market. Signer-mode markets are
    /// `WrongMode`; markets with no revealed spec `MarketNotConfigured`.
    /// Scaled (issue #26) and TWAP (issue #27) markets are `WrongMode` too:
    /// `snapshot_price`/`preview_price` work on the raw `PriceConfig` shape
    /// only (issue #37 will extend snapshots).
    fn price_config(env: &Env, market_id: u64) -> Result<PriceConfig, Error> {
        let storage = env.storage().persistent();
        if let Some(cfg) = storage.get(&DataKey::Price(market_id)) {
            return Ok(cfg);
        }
        if let Some(hybrid) = storage.get::<_, HybridConfig>(&DataKey::Hybrid(market_id)) {
            return Ok(hybrid.price);
        }
        if let Some(hybrid) = storage.get::<_, HybridConfigV2>(&DataKey::HybridV2(market_id)) {
            return Ok(hybrid.price);
        }
        if storage.has(&DataKey::PriceScaled(market_id))
            || storage.has(&DataKey::PriceTwap(market_id))
        {
            return Err(Error::WrongMode);
        }
        match Self::signer_authority(env, market_id) {
            Ok(_) => Err(Error::WrongMode),
            Err(_) => Err(Error::MarketNotConfigured),
        }
    }

    fn settle_price(
        env: &Env,
        market_core: &Address,
        market_id: u64,
        outcome: &Outcome,
        data: &PriceData,
        from_snapshot: bool,
    ) -> Result<(), Error> {
        core_call(
            MarketCoreClient::new(env, market_core)
                .try_resolve(&market_id, &to_core_outcome(outcome)),
        )?;
        Self::set_state(env, market_id, ResolutionState::Finalized);
        let close_time = Self::market_close_time(env, market_id)?;
        Self::bump_market_entries(env, market_id, close_time);
        PriceResolution {
            market_id,
            price: data.price,
            price_timestamp: data.timestamp,
            outcome: outcome.clone(),
        }
        .publish(env);
        PriceResolutionV2 {
            market_id,
            price: data.price,
            price_timestamp: data.timestamp,
            outcome: outcome.clone(),
            from_snapshot,
        }
        .publish(env);
        Ok(())
    }

    fn contains(list: &Vec<Address>, address: &Address) -> bool {
        list.iter().any(|candidate| candidate == *address)
    }

    fn assert_unconfigured(env: &Env, market_id: u64) -> Result<(), Error> {
        if Self::resolution_state(env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        let storage = env.storage().persistent();
        if storage.has(&DataKey::Price(market_id))
            || storage.has(&DataKey::PriceScaled(market_id))
            || storage.has(&DataKey::PriceTwap(market_id))
            || storage.has(&DataKey::Signers(market_id))
            || storage.has(&DataKey::WeightedKeys(market_id))
            || storage.has(&DataKey::Disputable(market_id))
            || storage.has(&DataKey::CommitteeSpec(market_id))
            || storage.has(&DataKey::Hybrid(market_id))
            || storage.has(&DataKey::HybridV2(market_id))
        {
            return Err(Error::MarketAlreadyConfigured);
        }
        Ok(())
    }

    /// Shared reveal pipeline for every entrypoint.
    fn reveal(
        env: &Env,
        market_id: u64,
        rule: &ResolutionSpec,
        commitment: &BytesN<32>,
    ) -> Result<(), Error> {
        Self::assert_unconfigured(env, market_id)?;
        Self::validate_rule(env, rule)?;
        bounds::validate_spec_bounds(env, rule)?;
        let close_time = Self::assert_matches_commitment(env, market_id, commitment)?;
        Self::store_rule(env, market_id, rule, close_time);
        Self::bump_market_entries(env, market_id, close_time);
        Ok(())
    }

    fn validate_rule(env: &Env, rule: &ResolutionSpec) -> Result<(), Error> {
        let valid = match rule {
            ResolutionSpec::Price(cfg) => cfg.threshold >= 0 && cfg.max_staleness != 0,
            ResolutionSpec::Signers(cfg) => {
                !cfg.signers.is_empty()
                    && cfg.threshold != 0
                    && cfg.threshold <= cfg.signers.len()
                    && cfg.dispute_window != 0
            }
            ResolutionSpec::WeightedKeys(cfg) => Self::weighted_config_is_valid(cfg),
            ResolutionSpec::SignersDisputable(cfg) => Self::disputable_config_is_valid(cfg),
            ResolutionSpec::Committee(cfg) => {
                // #297: the V2/V3 reveal path now validates the committee ref
                // through validate_committee_ref, shared with
                // register_committee_spec.
                Self::validate_committee_ref(env, cfg)?;
                true
            }
            ResolutionSpec::Hybrid(cfg) => {
                cfg.price.threshold >= 0
                    && cfg.price.max_staleness != 0
                    && !cfg.fallback.signers.is_empty()
                    && cfg.fallback.threshold != 0
                    && cfg.fallback.threshold <= cfg.fallback.signers.len()
                    && cfg.fallback.dispute_window != 0
                    && cfg.fallback_after > 0
                    && cfg.fallback_after >= cfg.price.max_staleness
            }
            ResolutionSpec::HybridV2(cfg) => {
                Self::validate_hybrid_v2(env, cfg).is_ok()
            }
        };
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidConfig)
        }
    }

    fn validate_hybrid_v2(env: &Env, cfg: &HybridConfigV2) -> Result<(), Error> {
        let price_ok = cfg.price.threshold >= 0
            && cfg.price.max_staleness != 0
            && cfg.fallback_after > 0
            && cfg.fallback_after >= cfg.price.max_staleness;
        if !price_ok {
            return Err(Error::InvalidConfig);
        }
        match &cfg.fallback {
            FallbackAuthority::Signers(s) => {
                if s.signers.is_empty()
                    || s.threshold == 0
                    || s.threshold > s.signers.len()
                    || s.dispute_window == 0
                {
                    return Err(Error::InvalidConfig);
                }
            }
            FallbackAuthority::WeightedKeys(w) => {
                if !Self::weighted_config_is_valid(w) {
                    return Err(Error::InvalidConfig);
                }
            }
            FallbackAuthority::Committee(r) => {
                Self::validate_committee_ref(env, r)?;
            }
        }
        Ok(())
    }

    /// Write a per-market key with the market's close-time-aware TTL.
    /// Unlike the flat `persist`, this guarantees the entry outlives the
    /// market's settlement horizon rather than just 60 days from write.
    fn persist_market<K, V>(env: &Env, key: &K, value: &V, close_time: u64)
    where
        K: soroban_sdk::IntoVal<Env, soroban_sdk::Val> + Clone,
        V: soroban_sdk::IntoVal<Env, soroban_sdk::Val>,
    {
        let target = ttl::market_target(env, close_time);
        env.storage().persistent().set(key, value);
        ttl::bump_persistent(env, key, target);
    }

    /// Compile-time exhaustiveness check: every `DataKey` variant must be classified
    /// here, or the match won't compile. Market-scoped entries use `market_target`;
    /// instance/global entries use `long_lived_target` or `bump_instance`.
    #[allow(dead_code)]
    fn ttl_class(key: &DataKey) -> &'static str {
        match key {
            // Non-market (instance/global) — bumped by bump_instance or long_lived_target
            DataKey::Admin => "global",
            DataKey::PendingAdmin => "global",
            DataKey::MarketCore => "global",
            DataKey::EvidenceConfig => "global",
            DataKey::NextCommitteeId => "global",
            // Committee registry — long-lived, not market-scoped
            DataKey::Committee(_) => "long-lived",
            DataKey::Rotation(_) => "long-lived",
            DataKey::MemberAt(_, _) => "long-lived",
            DataKey::EpochStart(_, _) => "long-lived",
            // Market-scoped — bumped via persist_market / bump_market_entries
            DataKey::Price(_) => "market",
            DataKey::PriceScaled(_) => "market",
            DataKey::PriceTwap(_) => "market",
            DataKey::Hybrid(_) => "market",
            DataKey::Signers(_) => "market",
            DataKey::WeightedKeys(_) => "market",
            DataKey::Disputable(_) => "market",
            DataKey::CommitteeSpec(_) => "market",
            DataKey::State(_) => "market",
            DataKey::ProposalV2(_) => "market",
            DataKey::Proposal(_) => "market",
            DataKey::AttestationV2(_, _, _) => "market",
            DataKey::Attestation(_, _, _) => "market",
            DataKey::CountV2(_, _) => "market",
            DataKey::Count(_, _) => "market",
            DataKey::EvidencePolicy(_) => "market",
            DataKey::EvidenceCount(_) => "market",
            DataKey::EvidenceUsed(_) => "market",
            DataKey::Evidence(_, _) => "market",
            DataKey::Cancels(_) => "market",
            DataKey::EscalationCount(_, _) => "market",
            DataKey::EscalationVote(_, _) => "market",
            DataKey::Dispute(_) => "market",
            DataKey::Snapshot(_) => "market",
            DataKey::Round(_) => "market",
            DataKey::SigSeen(_, _, _) => "market",
            DataKey::Weight(_, _, _) => "market",
            DataKey::AttestEpoch(_, _) => "market",
            DataKey::MarketEpoch(_) => "market",
            DataKey::HybridV2(_) => "market",
            DataKey::BountyToken => "global",
            DataKey::Bounty(_) => "market",
            // #326
            DataKey::SigSeenV2(_, _, _) => "market",
            DataKey::WeightV2(_, _, _) => "market",
            DataKey::AttestV1Disabled => "global",
            // #321
            DataKey::TwapGrid(_) => "market",
            DataKey::TwapSamples(_) => "market",
            DataKey::ScaledSnapshot(_) => "market",
            // #344
            DataKey::Guardian => "global",
            DataKey::PendingGuardian => "global",
            DataKey::VetoConfig => "global",
            DataKey::MarketGuardian(_) => "market",
            DataKey::PendingGuardianAct(_) => "market",
            DataKey::GuardianVeto(_, _) => "market",
        }
    }

    fn store_rule(env: &Env, market_id: u64, rule: &ResolutionSpec, close_time: u64) {
        let (key, state) = match rule {
            ResolutionSpec::Price(cfg) => {
                let key = DataKey::Price(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::Unconfigured)
            }
            ResolutionSpec::Signers(cfg) => {
                let key = DataKey::Signers(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::SignersPending)
            }
            ResolutionSpec::WeightedKeys(cfg) => {
                let key = DataKey::WeightedKeys(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::SignersPending)
            }
            ResolutionSpec::SignersDisputable(cfg) => {
                let key = DataKey::Disputable(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::SignersPending)
            }
            ResolutionSpec::Committee(cfg) => {
                let key = DataKey::CommitteeSpec(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::SignersPending)
            }
            ResolutionSpec::Hybrid(cfg) => {
                let key = DataKey::Hybrid(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::HybridPricePending)
            }
            ResolutionSpec::HybridV2(cfg) => {
                let key = DataKey::HybridV2(market_id);
                Self::persist_market(env, &key, cfg, close_time);
                (key, ResolutionState::HybridPricePending)
            }
        };
        if let Some((_, policy)) = Self::evidence_config_internal(env) {
            let p_key = DataKey::EvidencePolicy(market_id);
            Self::persist_market(env, &p_key, &policy, close_time);
        }
        Self::snapshot_guardian(env, market_id, close_time);
        Self::set_state(env, market_id, state);
    }

    /// Issue #26 counterpart of [`validate_rule`] for the scaled mode, which
    /// is not a `ResolutionSpec` variant (see
    /// [`register_scaled_price_spec`]).
    fn validate_scaled_rule(cfg: &ScaledPriceConfig) -> Result<(), Error> {
        let valid = cfg.threshold >= 0
            && cfg.max_staleness != 0
            && cfg.threshold_decimals <= MAX_THRESHOLD_DECIMALS;
        if valid {
            Ok(())
        } else {
            Err(Error::InvalidConfig)
        }
    }

    /// Issue #26 counterpart of [`store_rule`] for the scaled mode: same
    /// key + TTL + evidence-policy + state bookkeeping, different payload.
    /// Takes `close_time` so the spec key gets the market-aware TTL (#309).
    fn store_scaled_rule(env: &Env, market_id: u64, cfg: &ScaledPriceConfig, close_time: u64) {
        let key = DataKey::PriceScaled(market_id);
        Self::persist_market(env, &key, cfg, close_time);
        if let Some((_, policy)) = Self::evidence_config_internal(env) {
            let p_key = DataKey::EvidencePolicy(market_id);
            Self::persist_market(env, &p_key, &policy, close_time);
        }
        Self::snapshot_guardian(env, market_id, close_time);
        Self::set_state(env, market_id, ResolutionState::Unconfigured);
    }

    /// Issue #27 counterpart of [`validate_scaled_rule`] for the TWAP mode,
    /// plus the live feasibility check described in
    /// [`register_twap_spec`]: the grid period is read from the feed at
    /// registration, so an infeasible `window`/`min_samples` pair for that
    /// grid (or an unreachable/zero-period feed) fails before any
    /// commitment is spent. Static violations and infeasible slot counts
    /// are `InvalidConfig`; a trapping reflector is `PriceUnavailable`.
    fn validate_twap_rule(env: &Env, cfg: &TwapConfig) -> Result<u32, Error> {
        let static_ok = cfg.window > 0
            && cfg.min_samples >= 2
            && cfg.max_gap > 0
            && cfg.max_gap <= cfg.window
            && cfg.threshold >= 0;
        if !static_ok {
            return Err(Error::InvalidConfig);
        }
        let client = ReflectorPriceClient::new(env, &cfg.reflector);
        let Ok(Ok(resolution)) = client.try_resolution() else {
            return Err(Error::PriceUnavailable);
        };
        if resolution == 0 {
            // A zero-period feed divides by zero at resolve time; the market
            // cannot ever sample it on a grid. Reject at reveal (issue #27
            // step 2: catch unresolvable markets early).
            return Err(Error::InvalidConfig);
        }
        let slots = cfg.window / resolution as u64;
        if slots > MAX_TWAP_SAMPLES as u64 || (cfg.min_samples as u64) > slots {
            return Err(Error::InvalidConfig);
        }
        Ok(resolution)
    }

    /// Issue #27 counterpart of [`store_scaled_rule`] for the TWAP mode.
    /// Takes `close_time` so the spec key gets the market-aware TTL (#309).
    fn store_twap_rule(env: &Env, market_id: u64, cfg: &TwapConfig, close_time: u64) {
        let key = DataKey::PriceTwap(market_id);
        Self::persist_market(env, &key, cfg, close_time);
        if let Some((_, policy)) = Self::evidence_config_internal(env) {
            let p_key = DataKey::EvidencePolicy(market_id);
            Self::persist_market(env, &p_key, &policy, close_time);
        }
        Self::snapshot_guardian(env, market_id, close_time);
        Self::set_state(env, market_id, ResolutionState::Unconfigured);
    }

    fn evidence_config_internal(env: &Env) -> Option<(Address, EvidencePolicy)> {
        env.storage().instance().get(&DataKey::EvidenceConfig)
    }

    fn validate_committee_members(members: &Vec<Address>) -> Result<(), Error> {
        if members.is_empty() {
            return Err(Error::InvalidConfig);
        }
        if members.len() > MAX_COMMITTEE {
            return Err(Error::CommitteeTooLarge);
        }
        for (i, member) in members.iter().enumerate() {
            if members.iter().take(i).any(|earlier| earlier == member) {
                return Err(Error::DuplicateMember);
            }
        }
        Ok(())
    }

    fn load_committee(env: &Env, committee_id: u64) -> Result<Committee, Error> {
        let key = DataKey::Committee(committee_id);
        let comm: Committee = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::CommitteeNotFound)?;
        env.storage()
            .persistent()
            .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
        Ok(comm)
    }

    // ── #297: epoch binding helpers ───────────────────────────────────────

    /// Maximum `max_rotation_delta` a committee market may declare. Bounds the
    /// `epoch_at` walk-back footprint so a single attestation never reads more
    /// than `MAX_ROTATION_DELTA + 1` `EpochStart` entries.
    pub const MAX_ROTATION_DELTA: u32 = 16;

    /// Walk back from `current` epoch to the epoch whose `EpochStart` is <=
    /// `ts`, at most `max_steps + 1` reads. Returns the epoch in force at `ts`.
    /// For committees created before this change (no `EpochStart` for epoch 1),
    /// a missing entry at epoch 1 is treated as "started at creation" (0).
    fn epoch_at(
        env: &Env,
        committee_id: u64,
        current: u32,
        ts: u64,
        max_steps: u32,
    ) -> Result<u32, Error> {
        let mut epoch = current;
        let mut steps = 0u32;
        loop {
            let key = DataKey::EpochStart(committee_id, epoch);
            let started_at = env.storage().persistent().get::<_, u64>(&key);
            match started_at {
                Some(t) if t <= ts => return Ok(epoch),
                Some(_) => {}
                None => {
                    // Legacy committee without EpochStart: epoch 1 started at
                    // creation (treated as 0, which is <= any ts). Other epochs
                    // without EpochStart are unknown → fall back to current.
                    if epoch == 1 {
                        return Ok(1);
                    }
                }
            }
            if steps >= max_steps || epoch == 0 {
                return Err(Error::RotationBoundExceeded);
            }
            epoch = epoch.saturating_sub(1);
            steps += 1;
        }
    }

    /// Load the member set and threshold for a committee at a specific epoch.
    fn load_snapshot(env: &Env, committee_id: u64, epoch: u32) -> Result<CommitteeSnapshot, Error> {
        let key = DataKey::MemberAt(committee_id, epoch);
        let (members, threshold) = env
            .storage()
            .persistent()
            .get::<_, (Vec<Address>, u32)>(&key)
            .ok_or(Error::CommitteeNotFound)?;
        Ok(CommitteeSnapshot {
            epoch,
            members,
            threshold,
        })
    }

    /// Compute the epoch that was in force at `close_time` for a committee
    /// market, without writing. Used by views before pinning.
    fn compute_pinned_epoch(
        env: &Env,
        ref_spec: &CommitteeRef,
        close_time: u64,
    ) -> Result<u32, Error> {
        let comm = Self::load_committee(env, ref_spec.committee_id)?;
        if ref_spec.max_rotation_delta > Self::MAX_ROTATION_DELTA {
            return Err(Error::InvalidConfig);
        }
        let epoch = Self::epoch_at(
            env,
            ref_spec.committee_id,
            comm.epoch,
            close_time,
            ref_spec.max_rotation_delta,
        )?;
        if epoch < ref_spec.min_epoch
            || epoch.saturating_sub(ref_spec.min_epoch) > ref_spec.max_rotation_delta
        {
            return Err(Error::RotationBoundExceeded);
        }
        Ok(epoch)
    }

    /// Load or compute the pinned snapshot for a committee market. If the
    /// market is already pinned, use the stored epoch. If not, compute the
    /// would-be pin without writing (for views like `has_valid_proposal`).
    fn committee_snapshot(
        env: &Env,
        market_id: u64,
        ref_spec: &CommitteeRef,
        close_time: u64,
    ) -> Result<CommitteeSnapshot, Error> {
        if let Some((committee_id, epoch)) =
            env.storage().persistent().get::<_, (u64, u32)>(&DataKey::MarketEpoch(market_id))
        {
            return Self::load_snapshot(env, committee_id, epoch);
        }
        // Not yet pinned: compute the would-be pin.
        let epoch = Self::compute_pinned_epoch(env, ref_spec, close_time)?;
        Self::load_snapshot(env, ref_spec.committee_id, epoch)
    }

    /// Pin the epoch for a committee market: write `MarketEpoch` and bump
    /// `MemberAt`, `EpochStart`, and `CommitteeSpec` to the market target.
    fn pin_epoch_for_market(
        env: &Env,
        market_id: u64,
        ref_spec: &CommitteeRef,
        close_time: u64,
    ) -> Result<CommitteeSnapshot, Error> {
        let storage = env.storage().persistent();
        let pin_key = DataKey::MarketEpoch(market_id);
        if let Some((committee_id, epoch)) = storage.get::<_, (u64, u32)>(&pin_key) {
            // Already pinned: return the existing snapshot.
            return Self::load_snapshot(env, committee_id, epoch);
        }
        let epoch = Self::compute_pinned_epoch(env, ref_spec, close_time)?;
        let snapshot = Self::load_snapshot(env, ref_spec.committee_id, epoch)?;

        // Write the pin.
        let pin_value = (ref_spec.committee_id, epoch);
        Self::persist(env, &pin_key, &pin_value);

        // Bump the snapshot and epoch-start entries to the market target so
        // they survive until the market finalizes.
        let target = ttl::market_target(env, close_time);
        let member_key = DataKey::MemberAt(ref_spec.committee_id, epoch);
        if env.storage().persistent().has(&member_key) {
            ttl::bump_persistent(env, &member_key, target);
        }
        let epoch_start_key = DataKey::EpochStart(ref_spec.committee_id, epoch);
        if env.storage().persistent().has(&epoch_start_key) {
            ttl::bump_persistent(env, &epoch_start_key, target);
        }
        // Bump the CommitteeSpec entry too.
        let spec_key = DataKey::CommitteeSpec(market_id);
        if env.storage().persistent().has(&spec_key) {
            ttl::bump_persistent(env, &spec_key, target);
        }

        CommitteeEpochPinned {
            market_id,
            committee_id: ref_spec.committee_id,
            epoch,
        }
        .publish(env);

        Ok(snapshot)
    }

    /// #297: Validate a CommitteeRef against the live committee registry.
    /// Shared between `register_committee_spec` and the V2/V3 reveal path so
    /// both check existence, min_epoch, and dispute_window consistently.
    fn validate_committee_ref(env: &Env, cfg: &CommitteeRef) -> Result<(), Error> {
        if cfg.dispute_window == 0 {
            return Err(Error::InvalidConfig);
        }
        if cfg.max_rotation_delta > Self::MAX_ROTATION_DELTA {
            return Err(Error::InvalidConfig);
        }
        let committee = Self::load_committee(env, cfg.committee_id)?;
        if committee.epoch < cfg.min_epoch {
            return Err(Error::RotationBoundExceeded);
        }
        Ok(())
    }

    fn record_attestation(
        env: &Env,
        market_id: u64,
        signer: Address,
        outcome: AttestedOutcome,
        evidence: Option<u64>,
    ) -> Result<(), Error> {
        let authority = Self::signer_authority(env, market_id)?;
        let (threshold, members_opt) = match &authority {
            SignerAuthority::Signers(cfg) => {
                if !Self::contains(&cfg.signers, &signer) {
                    return Err(Error::NotSigner);
                }
                (cfg.threshold, None)
            }
            SignerAuthority::Disputable(cfg) => {
                if !Self::contains(&cfg.signers, &signer) {
                    return Err(Error::NotSigner);
                }
                (cfg.threshold, None)
            }
            SignerAuthority::Weighted(_) => return Err(Error::WrongMode),
            SignerAuthority::Committee(ref_spec, snapshot) => {
                // #297: pin the epoch on the first attestation after close.
                // The snapshot is already loaded; pin it to storage so future
                // reads use the pinned epoch. The epoch bound check is already
                // enforced by compute_pinned_epoch inside committee_snapshot.
                if !env.storage().persistent().has(&DataKey::MarketEpoch(market_id)) {
                    let close_time = Self::market_close_time(env, market_id)?;
                    Self::pin_epoch_for_market(env, market_id, ref_spec, close_time)?;
                }
                // Re-read the pinned snapshot to be sure we use the stored pin.
                let pinned = if let Some((cid, ep)) =
                    env.storage().persistent().get::<_, (u64, u32)>(&DataKey::MarketEpoch(market_id))
                {
                    Self::load_snapshot(env, cid, ep)?
                } else {
                    snapshot.clone()
                };
                if !Self::contains(&pinned.members, &signer) {
                    return Err(Error::NotSigner);
                }
                (pinned.threshold, Some(pinned.epoch))
            }
            SignerAuthority::Hybrid(cfg) => {
                if Self::resolution_state(env, market_id) != ResolutionState::HybridFallbackOpen {
                    return Err(Error::WrongMode);
                }
                if !Self::contains(&cfg.fallback.signers, &signer) {
                    return Err(Error::NotSigner);
                }
                (cfg.fallback.threshold, None)
            }
            // #314 hybrid-v2 fallback: address signers and committees attest
            // here once the fallback is open; weighted keys sign off-chain.
            SignerAuthority::HybridV2(cfg, snapshot) => {
                if Self::resolution_state(env, market_id) != ResolutionState::HybridFallbackOpen {
                    return Err(Error::WrongMode);
                }
                match (&cfg.fallback, snapshot) {
                    (FallbackAuthority::Signers(s), _) => {
                        if !Self::contains(&s.signers, &signer) {
                            return Err(Error::NotSigner);
                        }
                        (s.threshold, None)
                    }
                    (FallbackAuthority::Committee(_), Some(snap)) => {
                        if !Self::contains(&snap.members, &signer) {
                            return Err(Error::NotSigner);
                        }
                        (snap.threshold, Some(snap.epoch))
                    }
                    _ => return Err(Error::WrongMode),
                }
            }
        };

        let storage = env.storage().persistent();
        let policy = storage
            .get(&DataKey::EvidencePolicy(market_id))
            .or_else(|| Self::evidence_config_internal(env).map(|(_, p)| p))
            .unwrap_or(EvidencePolicy::Disabled);

        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(env, &market_core).try_get_market(&market_id))?;
        // Before any write: this is what keeps an `Invalid` proposal (and so
        // `void_market`, which has no close-time guard) from existing before
        // close.
        if env.ledger().timestamp() < market.close_time {
            return Err(Error::MarketNotClosed);
        }

        if let Some(trace_id) = evidence {
            if policy == EvidencePolicy::Disabled {
                return Err(Error::EvidenceDisabled);
            }
            let Some((registry, _)) = Self::evidence_config_internal(env) else {
                return Err(Error::EvidenceDisabled);
            };
            if storage.has(&DataKey::EvidenceUsed(trace_id)) {
                return Err(Error::EvidenceAlreadyUsed);
            }
            let trace =
                match registry_call(RegistryClient::new(env, &registry).try_get_trace(&trace_id)) {
                    Ok(trace) => trace,
                    // A missing trace (or a registry that cannot be read) is the
                    // same caller-facing condition: the cited evidence is not
                    // available. The registry's own numeric code is never leaked.
                    Err(_) => return Err(Error::EvidenceNotFound),
                };
            if trace.agent != signer {
                return Err(Error::EvidenceAuthorMismatch);
            }
            if trace.market_id != market_id {
                return Err(Error::EvidenceMarketMismatch);
            }
            if trace.published_at < market.close_time {
                return Err(Error::EvidenceTooEarly);
            }
            let count_key = DataKey::EvidenceCount(market_id);
            let count: u32 = storage.get(&count_key).unwrap_or(0);
            let ev_key = DataKey::Evidence(market_id, count);
            let att_ev = AttestationEvidence {
                signer: signer.clone(),
                outcome,
                trace_id,
                trace_hash: trace.trace_hash,
                attested_at: env.ledger().timestamp(),
            };
            Self::persist(env, &ev_key, &att_ev);
            Self::persist(env, &count_key, &(count + 1));
            Self::persist(env, &DataKey::EvidenceUsed(trace_id), &true);
        } else if policy == EvidencePolicy::Required {
            return Err(Error::EvidenceRequired);
        }

        Self::assert_not_disputed(env, market_id)?;
        if Self::resolution_state(env, market_id).is_terminal() {
            return Err(Error::AlreadyFinalized);
        }
        if Self::has_attested(env, market_id, outcome, &signer) {
            return Err(Error::AlreadyAttested);
        }

        Self::persist(
            env,
            &DataKey::AttestationV2(market_id, outcome, signer.clone()),
            &true,
        );
        // #16: attestation entries are not enumerable, so each is extended to
        // the market's close-time-aware target where it is written.
        ttl::bump_persistent(
            env,
            &DataKey::AttestationV2(market_id, outcome, signer.clone()),
            ttl::market_target(env, market.close_time),
        );
        if let Some(epoch) = members_opt {
            Self::persist(
                env,
                &DataKey::AttestEpoch(market_id, signer.clone()),
                &epoch,
            );
        }

        let count = Self::attestation_count(env, market_id, outcome) + 1;
        Self::save_attestation_count(env, market_id, outcome, count);

        Attested {
            market_id,
            signer,
            outcome,
            trace_id: evidence,
            count,
        }
        .publish(env);

        let quorum_reached = if members_opt.is_some() {
            Self::has_quorum(env, &authority, market_id, outcome)
        } else {
            count >= threshold
        };

        // See `attest` for the split-vote rule.
        let may_propose = match Self::load_proposal(env, market_id) {
            None => true,
            Some(pending) => {
                outcome == AttestedOutcome::Invalid && pending.outcome != AttestedOutcome::Invalid
            }
        };
        if quorum_reached && may_propose {
            Self::propose(env, market_id, outcome);
        }
        Self::bump_market_entries(env, market_id, market.close_time);
        Ok(())
    }

    /// Verifies `commitment` equals the market's `resolution_hash`.
    fn assert_matches_commitment(
        env: &Env,
        market_id: u64,
        commitment: &BytesN<32>,
    ) -> Result<u64, Error> {
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        let market =
            core_call(MarketCoreClient::new(env, &market_core).try_get_market(&market_id))?;
        if *commitment != market.resolution_hash {
            return Err(Error::SpecHashMismatch);
        }
        Ok(market.close_time)
    }

    fn market_close_time(env: &Env, market_id: u64) -> Result<u64, Error> {
        let market_core: Address = Self::instance_get(env, DataKey::MarketCore)?;
        Ok(MarketCoreClient::new(env, &market_core)
            .get_market(&market_id)
            .close_time)
    }

    /// Extends every per-market entry to the market's close-time-aware target.
    /// Called after each mutating entrypoint so an in-progress vote or a
    /// finalized market cannot archive mid-settlement.
    ///
    /// Per-signer and per-round keys (`AttestationV2`, `EscalationVote`,
    /// `SigSeen`, `Weight`, `AttestEpoch`, `Evidence`) are not enumerable here
    /// — they are bumped at write time (see `record_attestation`,
    /// `persist_market_signer`) and by the permissionless `keep_alive`
    /// entrypoint for long-idle markets.  Absent keys are skipped: `extend_ttl`
    /// panics on a missing key.
    fn bump_market_entries(env: &Env, market_id: u64, close_time: u64) {
        let target = ttl::market_target(env, close_time);
        let storage = env.storage().persistent();
        let scalar_keys = [
            DataKey::Price(market_id),
            DataKey::Signers(market_id),
            DataKey::WeightedKeys(market_id),
            DataKey::Disputable(market_id),
            DataKey::Proposal(market_id),
            DataKey::ProposalV2(market_id),
            DataKey::Snapshot(market_id),
            DataKey::State(market_id),
            DataKey::Round(market_id),
            DataKey::Dispute(market_id),
            DataKey::Count(market_id, Outcome::Yes),
            DataKey::Count(market_id, Outcome::No),
            // #16: `CountV2`/`ProposalV2` are the live tally/proposal keys after
            // the `AttestedOutcome` migration (ADR 0003); the legacy `Count`/
            // `Proposal` above are only read during migration, so the close-time
            // guarantee lives on the V2 variants.
            DataKey::CountV2(market_id, AttestedOutcome::Yes),
            DataKey::CountV2(market_id, AttestedOutcome::No),
            DataKey::CountV2(market_id, AttestedOutcome::Invalid),
            // #297: committee epoch-binding entries are bumped alongside the
            // market's other entries so they survive until finalization.
            DataKey::CommitteeSpec(market_id),
            DataKey::MarketEpoch(market_id),
            // #309: spec keys added after the original bump_market_entries list.
            // A PriceScaled / PriceTwap / Hybrid market written with the old
            // flat 60-day TTL would archive before its close_time for markets
            // more than 60 days out.
            DataKey::PriceScaled(market_id),
            DataKey::PriceTwap(market_id),
            DataKey::Hybrid(market_id),
            // #309: evidence and cancel tracking keys.
            DataKey::EvidencePolicy(market_id),
            DataKey::EvidenceCount(market_id),
            DataKey::EvidenceUsed(market_id),
            DataKey::Cancels(market_id),
            // #309: escalation aggregate keys (per-verdict, not per-signer).
            DataKey::EscalationCount(market_id, Verdict::Yes),
            DataKey::EscalationCount(market_id, Verdict::No),
            DataKey::EscalationCount(market_id, Verdict::Invalid),
            // #314: HybridV2 spec key.
            DataKey::HybridV2(market_id),
            // #321: TWAP grid pin, stored TWAP samples and the scaled snapshot.
            DataKey::TwapGrid(market_id),
            DataKey::TwapSamples(market_id),
            DataKey::ScaledSnapshot(market_id),
            // #344: guardian snapshot and a scheduled guardian act. Veto
            // votes are per member and bumped when written.
            DataKey::MarketGuardian(market_id),
            DataKey::PendingGuardianAct(market_id),
        ];
        for key in scalar_keys {
            if storage.has(&key) {
                ttl::bump_persistent(env, &key, target);
            }
        }
        // #297: also bump the pinned snapshot's MemberAt and EpochStart entries.
        // These are shared across markets; each market bumping them is idempotent.
        if let Some((committee_id, epoch)) = storage.get::<_, (u64, u32)>(&DataKey::MarketEpoch(market_id)) {
            let member_key = DataKey::MemberAt(committee_id, epoch);
            if storage.has(&member_key) {
                ttl::bump_persistent(env, &member_key, target);
            }
            let epoch_start_key = DataKey::EpochStart(committee_id, epoch);
            if storage.has(&epoch_start_key) {
                ttl::bump_persistent(env, &epoch_start_key, target);
            }
        }
    }

    /// Bump per-signer keys for a market from an external cursor, up to
    /// `limit` signers per call (capped at 16 to bound the footprint).
    ///
    /// Returns the next cursor position; 0 when the full signer list has been
    /// covered.  Callers (off-chain keepers or anyone) may paginate by calling
    /// repeatedly until the return value is 0.  This is the permissionless
    /// keep-alive path for long-idle markets that would otherwise let their
    /// per-signer entries archive before resolution.
    pub fn keep_alive(env: Env, market_id: u64, cursor: u32, limit: u32) -> Result<u32, Error> {
        ttl::bump_instance(&env);
        let close_time = Self::market_close_time(&env, market_id)?;
        let target = ttl::market_target(&env, close_time);
        let limit = limit.min(16);
        let storage = env.storage().persistent();

        // Walk the signer list from `cursor`, bumping per-signer attestation
        // and epoch keys for each address that has them.
        let signers_opt: Option<SignerConfig> = storage.get(&DataKey::Signers(market_id));
        let next_cursor = if let Some(cfg) = signers_opt {
            let signers = &cfg.signers;
            let total = signers.len();
            let mut i = cursor;
            let end = (cursor + limit).min(total);
            while i < end {
                if let Some(signer) = signers.get(i) {
                    for outcome in [AttestedOutcome::Yes, AttestedOutcome::No, AttestedOutcome::Invalid] {
                        let key = DataKey::AttestationV2(market_id, outcome, signer.clone());
                        if storage.has(&key) {
                            ttl::bump_persistent(&env, &key, target);
                        }
                    }
                    let attest_epoch_key = DataKey::AttestEpoch(market_id, signer.clone());
                    if storage.has(&attest_epoch_key) {
                        ttl::bump_persistent(&env, &attest_epoch_key, target);
                    }
                }
                i += 1;
            }
            if end >= total { 0 } else { end }
        } else {
            0
        };
        Ok(next_cursor)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use market_core::{Category, MarketStatus};
    use soroban_sdk::{
        contract, contractimpl,
        testutils::{
            storage::{Instance as _, Persistent as _},
            Address as _, Events as _, Ledger, MockAuth, MockAuthInvoke,
        },
        token::{self, StellarAssetClient},
        BytesN, IntoVal,
    };

    // ---- dual registration of market-core (coverage, issue #75) ---------------
    //
    // The wasm copy is what ships and what ADR 0002 requires the contract to be
    // *built* against, but code running inside the wasm VM is invisible to
    // `cargo llvm-cov`. A native `market-core` registration (a dev-dependency:
    // the duplicate `__constructor` export that forbids this in the wasm build
    // does not exist in a native test binary) runs the same scenarios as host
    // code. `MARKET_CORE_IMPL=native cargo test` flips the whole suite;
    // `both_modes!` pins individual scenarios to both.

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum McImpl {
        Wasm,
        Native,
    }

    std::thread_local! {
        static MC_OVERRIDE: core::cell::Cell<Option<McImpl>> = const { core::cell::Cell::new(None) };
    }

    fn mc_impl() -> McImpl {
        MC_OVERRIDE.with(|c| c.get()).unwrap_or_else(|| {
            match std::env::var("MARKET_CORE_IMPL").as_deref() {
                Ok("native") => McImpl::Native,
                _ => McImpl::Wasm,
            }
        })
    }

    /// Runs `f` with market-core registered as `how`, restoring the previous
    /// choice even if `f` panics.
    fn with_market_core<R>(how: McImpl, f: impl FnOnce() -> R) -> R {
        struct Restore(Option<McImpl>);
        impl Drop for Restore {
            fn drop(&mut self) {
                MC_OVERRIDE.with(|c| c.set(self.0));
            }
        }
        let _restore = Restore(MC_OVERRIDE.with(|c| c.replace(Some(how))));
        f()
    }

    /// `(admin, collateral, treasury, resolver, default_fee_bps, protocol_share_bps)`.
    fn register_market_core(
        env: &Env,
        args: (Address, Address, Address, Address, u32, u32),
    ) -> Address {
        match mc_impl() {
            McImpl::Wasm => env.register(market_core::WASM, args),
            McImpl::Native => env.register(
                ::market_core_native::MarketCore,
                ::market_core_native::MarketCoreArgs::__constructor(
                    &args.0, &args.1, &args.2, &args.3, &args.4, &args.5,
                ),
            ),
        }
    }

    /// Re-runs existing scenario tests (`#[test]` functions are plain functions
    /// too) once per market-core registration, as `<name>::wasm` and
    /// `<name>::native`.
    macro_rules! both_modes {
        ($($name:ident),+ $(,)?) => {$(
            mod $name {
                #[test]
                fn wasm() {
                    super::with_market_core(super::McImpl::Wasm, super::$name);
                }
                #[test]
                fn native() {
                    super::with_market_core(super::McImpl::Native, super::$name);
                }
            }
        )+};
    }

    #[contract]
    struct Sep40Mock;

    const MOCK_HISTORY: u32 = 0;
    const MOCK_DECIMALS: u32 = 1;
    const MOCK_RESOLUTION: u32 = 2;
    const MOCK_PANIC: u32 = 3;
    const MOCK_NEAREST: u32 = 4;

    #[contractimpl]
    impl Sep40Mock {
        pub fn set_config(env: Env, decimals: u32, resolution: u32) {
            env.storage().instance().set(&MOCK_DECIMALS, &decimals);
            env.storage().instance().set(&MOCK_RESOLUTION, &resolution);
        }

        pub fn set_panic(env: Env, on: bool) {
            env.storage().instance().set(&MOCK_PANIC, &on);
        }

        /// Deviate from SEP-40 exactness: `price(asset, ts)` then answers
        /// with the newest stored record at or before `ts` (issue #27's
        /// "some implementations return the nearest earlier record" edge).
        pub fn set_nearest(env: Env, on: bool) {
            env.storage().instance().set(&MOCK_NEAREST, &on);
        }

        /// Replaces the feed's history for `asset`. Records are only findable
        /// at their exact timestamps, so a record off the `resolution()` grid
        /// models a corrupt feed and stays unreachable by the aligned
        /// lookback.
        pub fn set_history(env: Env, asset: OracleAsset, history: Vec<PriceData>) {
            let mut all: soroban_sdk::Map<OracleAsset, Vec<PriceData>> = env
                .storage()
                .instance()
                .get(&MOCK_HISTORY)
                .unwrap_or_else(|| soroban_sdk::Map::new(&env));
            all.set(asset, history);
            env.storage().instance().set(&MOCK_HISTORY, &all);
        }

        fn guard(env: &Env) {
            let on: bool = env.storage().instance().get(&MOCK_PANIC).unwrap_or(false);
            if on {
                panic!("sep40 mock feed down");
            }
        }

        fn records(env: &Env, asset: &OracleAsset) -> Vec<PriceData> {
            let all: soroban_sdk::Map<OracleAsset, Vec<PriceData>> = env
                .storage()
                .instance()
                .get(&MOCK_HISTORY)
                .unwrap_or_else(|| soroban_sdk::Map::new(env));
            all.get(asset.clone()).unwrap_or_else(|| Vec::new(env))
        }

        /// Defaults to Reflector's public-feed shape: 14 decimals.
        pub fn decimals(env: Env) -> u32 {
            Self::guard(&env);
            env.storage().instance().get(&MOCK_DECIMALS).unwrap_or(14)
        }

        /// Default 1 s so fixtures written against the old mock keep
        /// resolving; grid behaviour is set explicitly per test.
        pub fn resolution(env: Env) -> u32 {
            Self::guard(&env);
            env.storage().instance().get(&MOCK_RESOLUTION).unwrap_or(1)
        }

        /// SEP-40 exactness: `Some` only when `timestamp` names a stored
        /// record of this asset. Under `set_nearest(true)` the newest
        /// record at or before `timestamp` answers instead (issue #27's
        /// duplicate-timestamp edge).
        pub fn price(env: Env, asset: OracleAsset, timestamp: u64) -> Option<PriceData> {
            Self::guard(&env);
            let nearest: bool = env.storage().instance().get(&MOCK_NEAREST).unwrap_or(false);
            let records = Self::records(&env, &asset);
            if nearest {
                let mut best: Option<PriceData> = None;
                for record in records.iter() {
                    if record.timestamp <= timestamp
                        && best.as_ref().is_none_or(|b| record.timestamp > b.timestamp)
                    {
                        best = Some(record);
                    }
                }
                return best;
            }
            records.iter().find(|record| record.timestamp == timestamp)
        }

        pub fn lastprice(env: Env, asset: OracleAsset) -> Option<PriceData> {
            Self::guard(&env);
            let records = Self::records(&env, &asset);
            let mut newest: Option<PriceData> = None;
            for record in records.iter() {
                let replace = match &newest {
                    Some(current) => record.timestamp >= current.timestamp,
                    None => true,
                };
                if replace {
                    newest = Some(record);
                }
            }
            newest
        }
    }

    const NETWORK_ID: [u8; 32] = [7; 32];

    struct Fixture {
        env: Env,
        admin: Address,
        resolver: ResolverClient<'static>,
        resolver_id: Address,
        market_core: MarketCoreClient<'static>,
        market_id: u64,
        signer_a: Address,
        signer_b: Address,
        reflector_id: Address,
        spec: ResolutionSpec,
    }

    /// Builds a market whose `resolution_hash` commits to whatever
    /// `ResolutionSpec` the closure returns, mirroring the real flow: the
    /// creator decides the resolution rule up front, then it is revealed
    /// later via `register_price_spec` / `register_signer_spec`.
    fn fixture(
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> ResolutionSpec,
    ) -> Fixture {
        fixture_with(spec_fn, |env, spec, _market_core| {
            legacy_spec_hash(env, spec)
        })
    }

    /// [`fixture`] with a custom market `close_time`, for grid-alignment tests.
    fn fixture_at(
        close_time: u64,
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> ResolutionSpec,
    ) -> Fixture {
        fixture_close_with(close_time, spec_fn, |env, spec, _market_core| {
            legacy_spec_hash(env, spec)
        })
    }

    /// Like [`fixture`], but `commit` chooses the `resolution_hash` the market
    /// is created with, given the rule and the market-core address, so V2
    /// envelopes can be committed to.
    fn fixture_with(
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> ResolutionSpec,
        commit: impl FnOnce(&Env, &ResolutionSpec, &Address) -> BytesN<32>,
    ) -> Fixture {
        fixture_close_with(2_000, spec_fn, commit)
    }

    fn fixture_close_with(
        close_time: u64,
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> ResolutionSpec,
        commit: impl FnOnce(&Env, &ResolutionSpec, &Address) -> BytesN<32>,
    ) -> Fixture {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_timestamp(1_000);
        env.ledger().set_network_id(NETWORK_ID);

        let admin = Address::generate(&env);
        let creator = Address::generate(&env);
        let signer_a = Address::generate(&env);
        let signer_b = Address::generate(&env);
        let treasury = Address::generate(&env);
        let resolver_id = Address::generate(&env);
        let reflector_id = env.register(Sep40Mock, ());

        let collateral = env.register_stellar_asset_contract_v2(admin.clone());
        let token = StellarAssetClient::new(&env, &collateral.address());
        token.mint(&creator, &(1_000 * 10_000_000_i128));

        let spec = spec_fn(&env, &reflector_id, &signer_a, &signer_b);
        let market_core_id = register_market_core(
            &env,
            (
                admin.clone(),
                collateral.address(),
                treasury.clone(),
                resolver_id.clone(),
                100u32,
                // Protocol keeps the whole fee; resolver tests do no splits.
                10_000u32,
            ),
        );
        let resolution_hash = commit(&env, &spec, &market_core_id);
        let market_core = MarketCoreClient::new(&env, &market_core_id);
        let market_id = market_core.create_market(
            &creator,
            &BytesN::from_array(&env, &[42u8; 32]),
            &resolution_hash,
            &soroban_sdk::String::from_str(&env, "ipfs://resolver-test"),
            &Category::Crypto,
            &close_time,
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        env.register_at(
            &resolver_id,
            Resolver,
            ResolverArgs::__constructor(&admin, &market_core_id, &admin),
        );
        let resolver = ResolverClient::new(&env, &resolver_id);

        Fixture {
            env,
            admin,
            resolver,
            resolver_id,
            market_core,
            market_id,
            signer_a,
            signer_b,
            reflector_id,
            spec,
        }
    }

    /// Issue #26 counterpart of [`fixture_close_with`]: the market's
    /// `resolution_hash` commits to `scaled_spec_hash(cfg)` — a domain-tagged
    /// `ScaledPriceConfig` preimage, not a `ResolutionSpec` variant (see
    /// [`register_scaled_price_spec`]). The returned `Fixture.spec` is a
    /// legacy `Price` placeholder that these tests never register; only the
    /// revealed scaled config matches this market's commitment.
    fn scaled_fixture_at(
        close_time: u64,
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> ScaledPriceConfig,
    ) -> (Fixture, ScaledPriceConfig) {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_timestamp(1_000);
        env.ledger().set_network_id(NETWORK_ID);

        let admin = Address::generate(&env);
        let creator = Address::generate(&env);
        let signer_a = Address::generate(&env);
        let signer_b = Address::generate(&env);
        let treasury = Address::generate(&env);
        let resolver_id = Address::generate(&env);
        let reflector_id = env.register(Sep40Mock, ());

        let collateral = env.register_stellar_asset_contract_v2(admin.clone());
        let token = StellarAssetClient::new(&env, &collateral.address());
        token.mint(&creator, &(1_000 * 10_000_000_i128));

        let scaled = spec_fn(&env, &reflector_id, &signer_a, &signer_b);
        let spec = ResolutionSpec::Price(price_spec(&env, &reflector_id));
        let market_core_id = env.register(
            market_core::WASM,
            (
                admin.clone(),
                collateral.address(),
                treasury.clone(),
                resolver_id.clone(),
                100u32,
                // Protocol keeps the whole fee; resolver tests do no splits.
                10_000u32,
            ),
        );
        let resolution_hash = scaled_spec_hash(&env, &scaled);
        let market_core = MarketCoreClient::new(&env, &market_core_id);
        let market_id = market_core.create_market(
            &creator,
            &BytesN::from_array(&env, &[42u8; 32]),
            &resolution_hash,
            &soroban_sdk::String::from_str(&env, "ipfs://resolver-test"),
            &Category::Crypto,
            &close_time,
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        env.register_at(
            &resolver_id,
            Resolver,
            ResolverArgs::__constructor(&admin, &market_core_id, &admin),
        );
        let resolver = ResolverClient::new(&env, &resolver_id);

        (
            Fixture {
                env,
                admin,
                resolver,
                resolver_id,
                market_core,
                market_id,
                signer_a,
                signer_b,
                reflector_id,
                spec,
            },
            scaled,
        )
    }

    /// Issue #27 counterpart of [`scaled_fixture_at`]: the market's
    /// `resolution_hash` commits to `twap_spec_hash(cfg)`. The returned
    /// `Fixture.spec` is a legacy `Price` placeholder these tests never
    /// register; only the revealed TWAP config matches the commitment.
    fn twap_fixture_at(
        close_time: u64,
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> TwapConfig,
    ) -> (Fixture, TwapConfig) {
        let env = Env::default();
        env.mock_all_auths();
        env.ledger().set_timestamp(1_000);
        env.ledger().set_network_id(NETWORK_ID);

        let admin = Address::generate(&env);
        let creator = Address::generate(&env);
        let signer_a = Address::generate(&env);
        let signer_b = Address::generate(&env);
        let treasury = Address::generate(&env);
        let resolver_id = Address::generate(&env);
        let reflector_id = env.register(Sep40Mock, ());

        let collateral = env.register_stellar_asset_contract_v2(admin.clone());
        let token = StellarAssetClient::new(&env, &collateral.address());
        token.mint(&creator, &(1_000 * 10_000_000_i128));

        let twap_cfg = spec_fn(&env, &reflector_id, &signer_a, &signer_b);
        let spec = ResolutionSpec::Price(price_spec(&env, &reflector_id));
        let market_core_id = env.register(
            market_core::WASM,
            (
                admin.clone(),
                collateral.address(),
                treasury.clone(),
                resolver_id.clone(),
                100u32,
                // Protocol keeps the whole fee; resolver tests do no splits.
                10_000u32,
            ),
        );
        let resolution_hash = twap_spec_hash(&env, &twap_cfg);
        let market_core = MarketCoreClient::new(&env, &market_core_id);
        let market_id = market_core.create_market(
            &creator,
            &BytesN::from_array(&env, &[42u8; 32]),
            &resolution_hash,
            &soroban_sdk::String::from_str(&env, "ipfs://resolver-test"),
            &Category::Crypto,
            &close_time,
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        env.register_at(
            &resolver_id,
            Resolver,
            ResolverArgs::__constructor(&admin, &market_core_id, &admin),
        );
        let resolver = ResolverClient::new(&env, &resolver_id);

        (
            Fixture {
                env,
                admin,
                resolver,
                resolver_id,
                market_core,
                market_id,
                signer_a,
                signer_b,
                reflector_id,
                spec,
            },
            twap_cfg,
        )
    }

    /// [`twap_fixture_at`] at the default `close_time` of 2_000.
    fn twap_fixture(
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> TwapConfig,
    ) -> (Fixture, TwapConfig) {
        twap_fixture_at(2_000, spec_fn)
    }

    fn twap_price_spec(
        env: &Env,
        reflector: &Address,
        threshold: i128,
        direction: PriceDirection,
        window: u64,
        min_samples: u32,
        max_gap: u64,
    ) -> TwapConfig {
        TwapConfig {
            reflector: reflector.clone(),
            asset: OracleAsset::Other(Symbol::new(env, "XLM")),
            threshold,
            direction,
            window,
            min_samples,
            max_gap,
        }
    }

    fn price_spec(env: &Env, reflector: &Address) -> PriceConfig {
        price_spec_at(env, reflector, 2_000, PriceDirection::Above, 10)
    }

    fn price_spec_at(
        env: &Env,
        reflector: &Address,
        threshold: i128,
        direction: PriceDirection,
        max_staleness: u64,
    ) -> PriceConfig {
        PriceConfig {
            reflector: reflector.clone(),
            asset: OracleAsset::Other(Symbol::new(env, "XLM")),
            threshold,
            direction,
            max_staleness,
        }
    }

    fn signer_spec(env: &Env, a: &Address, b: &Address) -> SignerConfig {
        SignerConfig {
            signers: Vec::from_array(env, [a.clone(), b.clone()]),
            threshold: 2,
            dispute_window: 100,
        }
    }

    fn v2_envelope(
        env: &Env,
        market_core: &Address,
        salt: [u8; 32],
        rule: &ResolutionSpec,
    ) -> ResolutionSpecV2 {
        ResolutionSpecV2 {
            version: 2,
            network_id: BytesN::from_array(env, &NETWORK_ID),
            market_core: market_core.clone(),
            salt: BytesN::from_array(env, &salt),
            rule: rule.clone(),
        }
    }

    fn envelope(f: &Fixture, salt: [u8; 32]) -> ResolutionSpecV2 {
        v2_envelope(&f.env, &f.market_core.address, salt, &f.spec)
    }

    /// A fixture whose market commits to the V2 envelope of the rule `spec_fn`
    /// returns, salted with `salt`.
    fn v2_fixture(
        salt: [u8; 32],
        spec_fn: impl FnOnce(&Env, &Address, &Address, &Address) -> ResolutionSpec,
    ) -> Fixture {
        fixture_with(spec_fn, move |env, rule, market_core| {
            spec_v2_hash(env, &v2_envelope(env, market_core, salt, rule))
        })
    }

    fn v2_signer_fixture(salt: [u8; 32]) -> Fixture {
        v2_fixture(salt, |env, _r, a, b| {
            ResolutionSpec::Signers(signer_spec(env, a, b))
        })
    }

    // ---- #149: resolution bounties ----------------------------------------

    /// Funds a bounty of `amount` from a fresh address and returns that funder.
    fn funded_bounty(f: &Fixture, amount: i128) -> Address {
        let funder = Address::generate(&f.env);
        let collateral = f.market_core.get_config().collateral;
        StellarAssetClient::new(&f.env, &collateral).mint(&funder, &amount);
        f.resolver.set_bounty_token(&collateral);
        f.resolver.fund_bounty(&funder, &f.market_id, &amount);
        funder
    }

    // spec: RS-FUND_BOUNTY-AUTH-1, RS-FUND_BOUNTY-POST-1, RS-FUND_BOUNTY-POST-2
    #[test]
    fn fund_bounty_escrows_tokens_in_resolver() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let funder = funded_bounty(&f, 500);
        let collateral = f.market_core.get_config().collateral;
        let coll = token::Client::new(&f.env, &collateral);
        assert_eq!(coll.balance(&f.resolver_id), 500);
        assert_eq!(coll.balance(&funder), 0);

        // A top-up from the same funder adds to the one escrow.
        StellarAssetClient::new(&f.env, &collateral).mint(&funder, &250);
        f.resolver.fund_bounty(&funder, &f.market_id, &250);
        assert_eq!(coll.balance(&f.resolver_id), 750);
    }

    // spec: RS-FUND_BOUNTY-PRE-3, RS-FUND_BOUNTY-PRE-4, RS-FUND_BOUNTY-ERR-3, RS-FUND_BOUNTY-ERR-4
    #[test]
    fn fund_bounty_rejects_second_funder_and_non_positive_amounts() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let funder = funded_bounty(&f, 500);
        let other = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_fund_bounty(&other, &f.market_id, &10),
            Err(Ok(Error::BountyFunderMismatch))
        );
        assert_eq!(
            f.resolver.try_fund_bounty(&funder, &f.market_id, &0),
            Err(Ok(Error::InvalidBounty))
        );
    }

    // spec: RS-FUND_BOUNTY-PRE-2, RS-FUND_BOUNTY-ERR-2
    #[test]
    fn fund_bounty_rejected_after_close() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let collateral = f.market_core.get_config().collateral;
        f.resolver.set_bounty_token(&collateral);
        let funder = Address::generate(&f.env);
        StellarAssetClient::new(&f.env, &collateral).mint(&funder, &100);
        f.env.ledger().set_timestamp(2_000);
        assert_eq!(
            f.resolver.try_fund_bounty(&funder, &f.market_id, &100),
            Err(Ok(Error::BountyFundingClosed))
        );
    }

    // spec: RS-SET_BOUNTY_TOKEN-PRE-2, RS-SET_BOUNTY_TOKEN-ERR-2
    #[test]
    fn set_bounty_token_accepts_only_market_collateral() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let other = f.env.register_stellar_asset_contract_v2(Address::generate(&f.env));
        assert_eq!(
            f.resolver.try_set_bounty_token(&other.address()),
            Err(Ok(Error::InvalidConfig))
        );
    }

    // spec: RS-RESOLVE_PRICE_FOR-POST-2, RS-PAY_BOUNTY-PRE-1, RS-PAY_BOUNTY-PRE-2, RS-PAY_BOUNTY-POST-1, RS-PAY_BOUNTY-POST-2, RS-PAY_BOUNTY-EVT-1
    #[test]
    fn resolve_price_for_pays_bounty_once() {
        let f = price_fixture(2_500, 1_999);
        let funder = funded_bounty(&f, 300);
        let caller = Address::generate(&f.env);
        let collateral = f.market_core.get_config().collateral;
        let coll = token::Client::new(&f.env, &collateral);
        f.env.ledger().set_timestamp(2_000);

        assert_eq!(
            f.resolver.resolve_price_for(&caller, &f.market_id),
            Outcome::Yes
        );
        assert_eq!(coll.balance(&caller), 300);
        assert_eq!(coll.balance(&f.resolver_id), 0);

        // The market is final, so a second finalization pays nothing.
        assert_eq!(
            f.resolver.try_resolve_price_for(&caller, &f.market_id),
            Err(Ok(Error::AlreadyFinalized))
        );
        assert_eq!(coll.balance(&caller), 300);
        // The escrow was paid, so the funder has nothing left to reclaim.
        assert_eq!(f.resolver.reclaim_bounty(&funder, &f.market_id), 0);
    }

    // spec: RS-RESOLVE_PRICE_FOR-ERR-1, RS-RECLAIM_BOUNTY-ERR-1
    #[test]
    fn failed_resolution_pays_nothing_and_keeps_escrow() {
        // No spec is revealed, so resolution fails and the escrow must stay put.
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let funder = funded_bounty(&f, 300);
        let caller = Address::generate(&f.env);
        let collateral = f.market_core.get_config().collateral;
        let coll = token::Client::new(&f.env, &collateral);
        f.env.ledger().set_timestamp(2_000);

        assert!(f
            .resolver
            .try_resolve_price_for(&caller, &f.market_id)
            .is_err());
        assert_eq!(coll.balance(&caller), 0);
        assert_eq!(coll.balance(&f.resolver_id), 300);
        assert_eq!(
            f.resolver.try_reclaim_bounty(&funder, &f.market_id),
            Err(Ok(Error::BountyNotFinal))
        );
    }

    // spec: RS-RECLAIM_BOUNTY-PRE-1, RS-RECLAIM_BOUNTY-POST-1, RS-RECLAIM_BOUNTY-EVT-1
    #[test]
    fn reclaim_bounty_refunds_funder_after_unpaid_finalization() {
        let f = price_fixture(2_500, 1_999);
        let funder = funded_bounty(&f, 300);
        f.env.ledger().set_timestamp(2_000);
        // Plain `resolve_price` does not pay the bounty to anyone.
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);

        assert_eq!(f.resolver.reclaim_bounty(&funder, &f.market_id), 300);
        let collateral = f.market_core.get_config().collateral;
        assert_eq!(token::Client::new(&f.env, &collateral).balance(&funder), 300);
    }

    // spec: RS-REFUND_BOUNTY-PRE-1, RS-REFUND_BOUNTY-POST-1, RS-REFUND_BOUNTY-POST-2, RS-REFUND_BOUNTY-EVT-1
    #[test]
    fn guardian_void_refunds_bounty_to_funder() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let funder = funded_bounty(&f, 300);
        // Never revealed, so the guardian may void once the reveal grace ends.
        f.env
            .ledger()
            .set_timestamp(2_000 + REVEAL_GRACE_SECS + 1);
        f.resolver
            .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);

        let collateral = f.market_core.get_config().collateral;
        let coll = token::Client::new(&f.env, &collateral);
        assert_eq!(coll.balance(&funder), 300);
        assert_eq!(coll.balance(&f.resolver_id), 0);
    }

    #[test]
    fn price_mode_resolves_from_historical_reflector_price() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let reflector = Sep40MockClient::new(&f.env, &f.reflector_id);
        reflector.set_history(
            &OracleAsset::Other(Symbol::new(&f.env, "XLM")),
            &Vec::from_array(
                &f.env,
                [PriceData {
                    price: 2_500,
                    timestamp: 1_999,
                }],
            ),
        );

        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);

        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
    }

    #[test]
    fn signer_mode_requires_threshold_and_waits_for_dispute_window() {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);

        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);

        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::No
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::No)
        );
    }

    #[test]
    fn rejects_revealed_spec_with_wrong_commitment() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let ResolutionSpec::Price(mut wrong_spec) = f.spec.clone() else {
            unreachable!()
        };
        wrong_spec.threshold = 9_999;

        assert_eq!(
            f.resolver
                .try_register_price_spec(&f.market_id, &wrong_spec),
            Err(Ok(Error::SpecHashMismatch))
        );
    }

    #[test]
    fn rejects_re_registering_an_already_configured_market() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &spec);
        assert_eq!(
            f.resolver.try_register_price_spec(&f.market_id, &spec),
            Err(Ok(Error::MarketAlreadyConfigured))
        );
    }

    #[test]
    fn guardian_can_cancel_a_disputed_proposal() {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);

        f.resolver
            .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
    }

    #[test]
    fn v2_reveal_rejected_once_legacy_spec_registered() {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        assert_eq!(
            f.resolver
                .try_register_spec_v2(&f.market_id, &envelope(&f, [9; 32])),
            Err(Ok(Error::MarketAlreadyConfigured))
        );
    }

    #[test]
    fn v2_reveal_accepted() {
        let f = v2_signer_fixture([9; 32]);
        f.resolver
            .register_spec_v2(&f.market_id, &envelope(&f, [9; 32]));
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::SignersPending
        );

        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::Yes);
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn v2_price_rule_reveal_accepted() {
        let f = v2_fixture([9; 32], |env, reflector, _a, _b| {
            ResolutionSpec::Price(price_spec(env, reflector))
        });
        f.resolver
            .register_spec_v2(&f.market_id, &envelope(&f, [9; 32]));
        f.env.as_contract(&f.resolver_id, || {
            assert!(f
                .env
                .storage()
                .persistent()
                .has(&DataKey::Price(f.market_id)));
        });
    }

    #[test]
    fn v2_wrong_network_rejected() {
        let f = v2_signer_fixture([9; 32]);
        let mut spec = envelope(&f, [9; 32]);
        spec.network_id = BytesN::from_array(&f.env, &[8; 32]);
        assert_eq!(
            f.resolver.try_register_spec_v2(&f.market_id, &spec),
            Err(Ok(Error::DomainMismatch))
        );
    }

    #[test]
    fn v2_wrong_market_core_rejected() {
        let f = v2_signer_fixture([9; 32]);
        let mut spec = envelope(&f, [9; 32]);
        spec.market_core = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_register_spec_v2(&f.market_id, &spec),
            Err(Ok(Error::DomainMismatch))
        );
    }

    #[test]
    fn v2_wrong_salt_rejected() {
        let f = v2_signer_fixture([9; 32]);
        assert_eq!(
            f.resolver
                .try_register_spec_v2(&f.market_id, &envelope(&f, [10; 32])),
            Err(Ok(Error::SpecHashMismatch))
        );
    }

    #[test]
    fn v2_zero_salt_and_unknown_version_rejected() {
        let f = v2_signer_fixture([0; 32]);
        assert_eq!(
            f.resolver
                .try_register_spec_v2(&f.market_id, &envelope(&f, [0; 32])),
            Err(Ok(Error::InvalidConfig))
        );
        let mut spec = envelope(&f, [9; 32]);
        spec.version = 3;
        assert_eq!(
            f.resolver.try_register_spec_v2(&f.market_id, &spec),
            Err(Ok(Error::InvalidConfig))
        );
    }

    #[test]
    fn legacy_reveal_of_v2_commitment_rejected() {
        let f = v2_signer_fixture([9; 32]);
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        assert_eq!(
            f.resolver.try_register_signer_spec(&f.market_id, &spec),
            Err(Ok(Error::SpecHashMismatch))
        );
    }

    /// Both preimages hash with sha256, so disjoint hashes follow from disjoint
    /// preimages: a legacy preimage starts with the `ScValType::Vec` tag
    /// (`00 00 00 10`) and a V2 preimage with ASCII `SPEC_DOMAIN`.
    #[test]
    fn v2_and_legacy_hash_spaces_disjoint() {
        let f = v2_signer_fixture([9; 32]);
        let env = &f.env;
        let vec_tag = Bytes::from_array(env, &[0, 0, 0, 16]);
        let domain_tag = Bytes::from_slice(env, &SPEC_DOMAIN.as_bytes()[..4]);
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..64 {
            let rule = if next() % 2 == 0 {
                ResolutionSpec::Price(PriceConfig {
                    reflector: f.reflector_id.clone(),
                    asset: OracleAsset::Other(Symbol::new(env, "XLM")),
                    threshold: (next() >> 1) as i128,
                    direction: PriceDirection::Above,
                    max_staleness: next() | 1,
                })
            } else {
                ResolutionSpec::Signers(SignerConfig {
                    signers: Vec::from_array(env, [f.signer_a.clone()]),
                    threshold: 1,
                    dispute_window: next() | 1,
                })
            };
            let salt = [(next() & 0xff) as u8 | 1; 32];
            let spec = v2_envelope(env, &f.market_core.address, salt, &rule);
            assert_ne!(legacy_spec_hash(env, &rule), spec_v2_hash(env, &spec));
            assert_eq!(rule.to_xdr(env).slice(0..4), vec_tag);
            assert_ne!(domain_tag, vec_tag);
        }
    }

    // ----- expiry (liveness fallback) -------------------------------------

    /// `close_time` in the fixture is 2_000.
    const DEADLINE: u64 = 2_000 + RESOLUTION_GRACE_SECS;

    fn signer_fixture() -> Fixture {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        f
    }

    fn price_fixture(price: i128, price_timestamp: u64) -> Fixture {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        Sep40MockClient::new(&f.env, &f.reflector_id).set_history(
            &spec.asset,
            &Vec::from_array(
                &f.env,
                [PriceData {
                    price,
                    timestamp: price_timestamp,
                }],
            ),
        );
        f.resolver.register_price_spec(&f.market_id, &spec);
        f
    }

    fn assert_expired_event(f: &Fixture, mode: ExpiryMode) {
        let expected = MarketExpired {
            market_id: f.market_id,
            close_time: 2_000,
            deadline: DEADLINE,
            mode,
        };
        let events = f.env.events().all().filter_by_contract(&f.resolver_id);
        assert_eq!(
            events,
            [soroban_sdk::Event::to_xdr(
                &expected,
                &f.env,
                &f.resolver_id
            )]
        );
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Expired);
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Void
        );
    }

    #[test]
    fn resolution_deadline_is_close_time_plus_grace() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        assert_eq!(f.resolver.resolution_deadline(&f.market_id), DEADLINE);
    }

    #[test]
    fn expire_rejects_before_deadline() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        f.env.ledger().set_timestamp(DEADLINE - 1);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::DeadlineNotReached))
        );
    }

    #[test]
    fn expire_voids_unrevealed_market_after_deadline() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_expired_event(&f, ExpiryMode::Unrevealed);
    }

    #[test]
    fn expire_resolves_price_market_when_feed_is_valid() {
        let f = price_fixture(2_500, 1_999);
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
    }

    #[test]
    fn expire_voids_price_market_with_stale_feed() {
        let f = price_fixture(2_500, 1);
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_expired_event(&f, ExpiryMode::Price);
    }

    #[test]
    fn expire_voids_price_market_whose_feed_traps() {
        // `a` is a generated address with no contract deployed, so the feed
        // call fails inside the host.
        let f = fixture(|env, _reflector, a, _b| ResolutionSpec::Price(price_spec(env, a)));
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_expired_event(&f, ExpiryMode::Price);
    }

    #[test]
    fn expire_refuses_when_signer_proposal_is_finalizable() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);

        f.env.ledger().set_timestamp(DEADLINE);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::ResolutionAvailable))
        );
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::No
        );
    }

    #[test]
    fn expire_waits_for_open_dispute_window() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(DEADLINE - 50);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::Yes);

        // Deadline passes with 50s of the 100s dispute window left.
        f.env.ledger().set_timestamp(DEADLINE);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::ResolutionAvailable))
        );
        f.env.ledger().set_timestamp(DEADLINE + 50);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn expire_voids_signer_market_once_proposal_is_cancelled() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);
        f.resolver
            .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);

        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_expired_event(&f, ExpiryMode::Signers);
    }

    #[test]
    fn register_spec_rejected_after_expiry() {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        assert_eq!(
            f.resolver.try_register_signer_spec(&f.market_id, &spec),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn attest_rejected_after_expiry() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn guardian_void_rejected_after_expiry() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_eq!(
            f.resolver
                .try_guardian_void_market(&f.market_id, &GuardianReason::SignersStalled),
            Err(Ok(Error::AlreadyFinalized))
        );
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn expire_and_resolve_price_same_ledger_second_call_fails() {
        let f = price_fixture(2_500, 1_999);
        f.env.ledger().set_timestamp(DEADLINE - 1);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::DeadlineNotReached))
        );
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);

        // The same timestamp is now past the deadline; whoever runs second loses.
        f.env.ledger().set_timestamp(DEADLINE);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::AlreadyFinalized))
        );
        assert_eq!(
            f.resolver.try_resolve_price(&f.market_id),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn expire_is_permissionless() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        f.env.ledger().set_timestamp(DEADLINE);
        f.env.set_auths(&[]);
        f.resolver.expire_market(&f.market_id);
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Expired);
    }

    // ----- weighted Ed25519 committee -------------------------------------

    fn key(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    fn weighted_key(env: &Env, seed: u8, weight: u32) -> WeightedKey {
        WeightedKey {
            pubkey: BytesN::from_array(env, key(seed).verifying_key().as_bytes()),
            weight,
        }
    }

    fn weighted_config(env: &Env, weights: &[(u8, u32)], threshold: u32) -> WeightedKeyConfig {
        let mut signers = Vec::new(env);
        for (seed, weight) in weights {
            signers.push_back(weighted_key(env, *seed, *weight));
        }
        WeightedKeyConfig {
            signers,
            weight_threshold: threshold,
            dispute_window: 100,
        }
    }

    /// Keys 1, 2, 3 with weights 2, 1, 1 (total 4) and threshold 3.
    fn weighted_fixture() -> Fixture {
        let f = fixture(|env, _r, _a, _b| {
            ResolutionSpec::WeightedKeys(weighted_config(env, &[(1, 2), (2, 1), (3, 1)], 3))
        });
        let ResolutionSpec::WeightedKeys(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_weighted_key_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);
        f
    }

    fn message_for(f: &Fixture, resolver: &Address, round: u32, outcome: &Outcome) -> Bytes {
        let hash = f.market_core.get_market(&f.market_id).resolution_hash;
        f.env.as_contract(resolver, || {
            Resolver::attestation_message(&f.env, f.market_id, round, outcome, &hash)
        })
    }

    fn sign_message(f: &Fixture, seed: u8, message: &Bytes) -> (BytesN<32>, BytesN<64>) {
        use ed25519_dalek::Signer;
        let signing = key(seed);
        let signature = signing.sign(&bytes_to_vec(message)).to_bytes();
        (
            BytesN::from_array(&f.env, signing.verifying_key().as_bytes()),
            BytesN::from_array(&f.env, &signature),
        )
    }

    fn sign(f: &Fixture, seed: u8, round: u32, outcome: &Outcome) -> (BytesN<32>, BytesN<64>) {
        sign_message(f, seed, &message_for(f, &f.resolver_id, round, outcome))
    }

    fn sigs(f: &Fixture, list: &[(BytesN<32>, BytesN<64>)]) -> Vec<(BytesN<32>, BytesN<64>)> {
        Vec::from_slice(&f.env, list)
    }

    #[test]
    fn weighted_keys_reach_threshold_and_finalize() {
        let f = weighted_fixture();
        let batch = sigs(
            &f,
            &[sign(&f, 1, 0, &Outcome::No), sign(&f, 2, 0, &Outcome::No)],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::No, &0, &batch);

        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::No
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::No)
        );
    }

    #[test]
    fn weights_accumulate_across_calls_and_never_restart_the_window() {
        let f = weighted_fixture();
        let one = |seed| sigs(&f, &[sign(&f, seed, 0, &Outcome::Yes)]);
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &one(2));
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &one(3));
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &one(1));

        // A later signature past the threshold must not push proposed_at out.
        f.env.ledger().set_timestamp(2_050);
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &one(1));
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn weighted_duplicate_sig_ignored() {
        let f = weighted_fixture();
        let dup = sign(&f, 1, 0, &Outcome::Yes);
        let batch = sigs(&f, &[dup.clone(), dup.clone(), dup]);
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &batch);
        f.env.ledger().set_timestamp(2_100);
        // Weight 2 of 3: three copies of one key must not reach the threshold.
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
    }

    #[test]
    fn non_member_sig_ignored() {
        let f = weighted_fixture();
        let outsider = sign(&f, 99, 0, &Outcome::Yes);
        f.resolver.submit_signatures(
            &f.market_id,
            &Outcome::Yes,
            &0,
            &sigs(&f, core::slice::from_ref(&outsider)),
        );
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
        let batch = sigs(
            &f,
            &[
                outsider,
                sign(&f, 1, 0, &Outcome::Yes),
                sign(&f, 3, 0, &Outcome::Yes),
            ],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &batch);
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn invalid_sig_aborts_batch() {
        let f = weighted_fixture();
        let forged = (
            sign(&f, 2, 0, &Outcome::Yes).0,
            sign(&f, 2, 0, &Outcome::No).1,
        );
        let batch = sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes), forged]);
        assert!(f
            .resolver
            .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &batch)
            .is_err());

        // Nothing from the aborted batch was recorded: key 1 can still sign.
        let good = sigs(
            &f,
            &[sign(&f, 1, 0, &Outcome::Yes), sign(&f, 2, 0, &Outcome::Yes)],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &good);
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn stale_round_rejected_after_cancel() {
        let f = weighted_fixture();
        let old = sigs(
            &f,
            &[sign(&f, 1, 0, &Outcome::Yes), sign(&f, 2, 0, &Outcome::Yes)],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &old);
        assert_eq!(f.resolver.current_round(&f.market_id), 0);

        f.resolver
            .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);
        assert_eq!(f.resolver.current_round(&f.market_id), 1);
        assert_eq!(
            f.resolver
                .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &old),
            Err(Ok(Error::StaleRound))
        );
        // Relabelling the old signatures as round 1 fails verification.
        assert!(f
            .resolver
            .try_submit_signatures(&f.market_id, &Outcome::Yes, &1, &old)
            .is_err());

        let fresh = sigs(
            &f,
            &[sign(&f, 1, 1, &Outcome::No), sign(&f, 3, 1, &Outcome::No)],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::No, &1, &fresh);
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::No
        );
    }

    #[test]
    fn key_cannot_sign_both_outcomes() {
        let f = weighted_fixture();
        let yes = sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes)]);
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &yes);
        // Key 1 (weight 2) already spent its vote on Yes; with it counted for
        // No as well, keys 1 + 3 would reach the threshold of 3.
        let no = sigs(
            &f,
            &[sign(&f, 1, 0, &Outcome::No), sign(&f, 3, 0, &Outcome::No)],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::No, &0, &no);
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
    }

    #[test]
    fn wrong_network_signature_fails() {
        let f = weighted_fixture();
        f.env.ledger().set_network_id([8; 32]);
        let foreign = sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes)]);
        f.env.ledger().set_network_id(NETWORK_ID);
        assert!(f
            .resolver
            .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &foreign)
            .is_err());
    }

    #[test]
    fn wrong_resolver_signature_fails() {
        let f = weighted_fixture();
        let other = f.env.register(
            Resolver,
            (
                f.admin.clone(),
                f.market_core.address.clone(),
                f.admin.clone(),
            ),
        );
        let message = message_for(&f, &other, 0, &Outcome::Yes);
        let foreign = sigs(&f, &[sign_message(&f, 1, &message)]);
        assert!(f
            .resolver
            .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &foreign)
            .is_err());
    }

    #[test]
    fn submit_signatures_guards() {
        let f = weighted_fixture();
        let batch = sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes)]);

        f.env.ledger().set_timestamp(1_999);
        assert_eq!(
            f.resolver
                .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &batch),
            Err(Ok(Error::MarketNotClosed))
        );
        f.env.ledger().set_timestamp(2_000);

        let mut too_many = Vec::new(&f.env);
        for _ in 0..=MAX_SIGS_PER_CALL {
            too_many.push_back(batch.get(0).unwrap());
        }
        assert_eq!(
            f.resolver
                .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &too_many),
            Err(Ok(Error::TooManySignatures))
        );

        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_eq!(
            f.resolver
                .try_submit_signatures(&f.market_id, &Outcome::Yes, &0, &batch),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn expire_refuses_a_pending_weighted_proposal() {
        let f = weighted_fixture();
        let batch = sigs(
            &f,
            &[sign(&f, 1, 0, &Outcome::Yes), sign(&f, 2, 0, &Outcome::Yes)],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &batch);
        f.env.ledger().set_timestamp(DEADLINE);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::ResolutionAvailable))
        );
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn max_sigs_per_call_budget() {
        let seeds: std::vec::Vec<u8> = (1..=MAX_WEIGHTED_SIGNERS as u8).collect();
        let weights: std::vec::Vec<(u8, u32)> = seeds.iter().map(|s| (*s, 1)).collect();
        let f = fixture(|env, _r, _a, _b| {
            ResolutionSpec::WeightedKeys(weighted_config(env, &weights, 17))
        });
        let ResolutionSpec::WeightedKeys(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_weighted_key_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);

        let message = message_for(&f, &f.resolver_id, 0, &Outcome::Yes);
        let batch: std::vec::Vec<_> = seeds
            .iter()
            .map(|seed| sign_message(&f, *seed, &message))
            .collect();
        f.env.cost_estimate().budget().reset_unlimited();
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &sigs(&f, &batch));

        let used = f.env.cost_estimate().resources();
        std::println!(
            "submit_signatures x{}: {} instructions, {} memory bytes",
            MAX_SIGS_PER_CALL,
            used.instructions,
            used.mem_bytes
        );
        // Recorded for 32 signatures: 17.5M instructions / 1.7 MB here (native
        // contract) and 23.1M / 2.9 MB with the compiled wasm resolver and
        // market-core, i.e. under 6% / 7% of the limits. Network limits per
        // transaction (`stellar network settings`, testnet and mainnet):
        // 400M instructions, 40 MiB memory; stay under 60% of both.
        assert!(used.instructions <= 240_000_000);
        assert!(used.mem_bytes <= 25_165_824);
    }

    #[test]
    fn register_weighted_validates_config() {
        let f = fixture(|env, _r, _a, _b| {
            ResolutionSpec::WeightedKeys(weighted_config(env, &[(1, 1)], 1))
        });
        let env = &f.env;
        let duplicate_keys = weighted_config(env, &[(1, 1), (1, 1)], 1);
        let threshold_above_total = weighted_config(env, &[(1, 1), (2, 1)], 3);
        let zero_weight = weighted_config(env, &[(1, 0), (2, 1)], 1);
        let zero_threshold = weighted_config(env, &[(1, 1)], 0);
        let weight_overflow = weighted_config(env, &[(1, u32::MAX), (2, 1)], 1);
        let mut empty = weighted_config(env, &[], 1);
        let mut zero_window = weighted_config(env, &[(1, 1)], 1);
        zero_window.dispute_window = 0;
        let too_many: std::vec::Vec<(u8, u32)> = (1..=MAX_WEIGHTED_SIGNERS as u8 + 1)
            .map(|s| (s, 1))
            .collect();
        let over_cap = weighted_config(env, &too_many, 1);
        empty.dispute_window = 100;

        for invalid in [
            duplicate_keys,
            threshold_above_total,
            zero_weight,
            zero_threshold,
            weight_overflow,
            empty,
            zero_window,
            over_cap,
        ] {
            // Validation runs before the commitment check, so the hash is moot.
            assert_eq!(
                f.resolver
                    .try_register_weighted_key_spec(&f.market_id, &invalid),
                Err(Ok(Error::InvalidConfig))
            );
        }
        assert_eq!(
            f.resolver
                .try_register_weighted_key_spec(&f.market_id, &weighted_config(env, &[(2, 1)], 1)),
            Err(Ok(Error::SpecHashMismatch))
        );
    }

    // ----- bonded disputes -------------------------------------------------

    const BOND: i128 = 25 * 10_000_000;

    struct DisputeFixture {
        f: Fixture,
        disputer: Address,
        members: std::vec::Vec<Address>,
    }

    /// A `SignersDisputable` market (signers a, b, threshold 2, window 100,
    /// escalation timeout 1_000) whose signers proposed `No` at t = 2_000.
    /// `committee` selects a 2-of-3 escalation committee over the guardian.
    fn dispute_fixture(committee: bool) -> DisputeFixture {
        let members = std::cell::RefCell::new(std::vec::Vec::new());
        let f = fixture(|env, _r, a, b| {
            let escalation = if committee {
                let list: std::vec::Vec<Address> = (0..3).map(|_| Address::generate(env)).collect();
                members.borrow_mut().extend(list.iter().cloned());
                Escalation::Committee(Vec::from_slice(env, &list), 2)
            } else {
                Escalation::Guardian
            };
            ResolutionSpec::SignersDisputable(DisputableSignerConfig {
                signers: Vec::from_array(env, [a.clone(), b.clone()]),
                threshold: 2,
                dispute_window: 100,
                dispute_bond: BOND,
                escalation,
                escalation_timeout: 1_000,
            })
        });
        let ResolutionSpec::SignersDisputable(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_disputable_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);

        let disputer = Address::generate(&f.env);
        let collateral = f.market_core.get_config().collateral;
        StellarAssetClient::new(&f.env, &collateral).mint(&disputer, &(2 * BOND));
        DisputeFixture {
            f,
            disputer,
            members: members.into_inner(),
        }
    }

    fn balance(d: &DisputeFixture, who: &Address) -> i128 {
        token::Client::new(&d.f.env, &d.f.market_core.get_config().collateral).balance(who)
    }

    /// Solvency: the resolver holds exactly the bonds it has not paid out.
    fn assert_escrow(d: &DisputeFixture, expected: i128) {
        assert_eq!(balance(d, &d.f.resolver_id), expected);
    }

    fn open(d: &DisputeFixture) {
        d.f.resolver
            .dispute(&d.f.market_id, &d.disputer, &Some(Outcome::Yes));
        assert_escrow(d, BOND);
        assert_eq!(
            d.f.resolver.state(&d.f.market_id),
            ResolutionState::Disputed
        );
    }

    fn status(d: &DisputeFixture) -> MarketStatus {
        d.f.market_core.get_market(&d.f.market_id).status
    }

    #[test]
    fn dispute_freezes_finalization() {
        let d = dispute_fixture(false);
        open(&d);
        d.f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            d.f.resolver.try_finalize_signers(&d.f.market_id),
            Err(Ok(Error::DisputeActive))
        );
        assert_eq!(status(&d), MarketStatus::Open);
    }

    #[test]
    fn dispute_after_window_rejected() {
        let d = dispute_fixture(false);
        d.f.env.ledger().set_timestamp(2_500);
        assert_eq!(
            d.f.resolver.try_dispute(&d.f.market_id, &d.disputer, &None),
            Err(Ok(Error::DisputeWindowClosed))
        );
        assert_escrow(&d, 0);
    }

    #[test]
    fn dispute_at_exact_window_end() {
        let d = dispute_fixture(false);
        // At proposed_at + dispute_window finalization opens and disputes close.
        d.f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            d.f.resolver.try_dispute(&d.f.market_id, &d.disputer, &None),
            Err(Ok(Error::DisputeWindowClosed))
        );
        assert_eq!(
            d.f.resolver.finalize_signers(&d.f.market_id),
            AttestedOutcome::No
        );

        let d = dispute_fixture(false);
        d.f.env.ledger().set_timestamp(2_099);
        d.f.resolver.dispute(&d.f.market_id, &d.disputer, &None);
        assert_escrow(&d, BOND);
    }

    #[test]
    fn double_dispute_rejected() {
        let d = dispute_fixture(false);
        open(&d);
        assert_eq!(
            d.f.resolver.try_dispute(&d.f.market_id, &d.disputer, &None),
            Err(Ok(Error::DisputeActive))
        );
        assert_escrow(&d, BOND);
    }

    #[test]
    fn dispute_preconditions() {
        let d = dispute_fixture(false);
        assert_eq!(
            d.f.resolver
                .try_dispute(&d.f.market_id, &d.disputer, &Some(Outcome::No)),
            Err(Ok(Error::InvalidConfig))
        );
        d.f.resolver
            .cancel_proposal(&d.f.market_id, &GuardianReason::DisputeUpheld);
        assert_eq!(
            d.f.resolver.try_dispute(&d.f.market_id, &d.disputer, &None),
            Err(Ok(Error::NoProposal))
        );

        let legacy = signer_fixture();
        assert_eq!(
            legacy
                .resolver
                .try_dispute(&legacy.market_id, &legacy.signer_a, &None),
            Err(Ok(Error::MarketNotConfigured))
        );
    }

    #[test]
    fn guardian_upholds_proposal_disputer_loses_bond() {
        let d = dispute_fixture(false);
        open(&d);
        let treasury = d.f.market_core.get_config().treasury;
        d.f.resolver.settle_dispute(&d.f.market_id, &Verdict::No);
        assert_eq!(status(&d), MarketStatus::Resolved(market_core::Outcome::No));
        assert_eq!(
            d.f.resolver.state(&d.f.market_id),
            ResolutionState::Finalized
        );
        assert_escrow(&d, BOND);

        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_escrow(&d, 0);
        assert_eq!(balance(&d, &treasury), BOND);
        assert_eq!(balance(&d, &d.disputer), BOND);
        assert_eq!(
            d.f.resolver.try_claim_dispute_bond(&d.f.market_id),
            Err(Ok(Error::NoDispute))
        );
    }

    #[test]
    fn guardian_overturns_proposal_disputer_refunded() {
        let d = dispute_fixture(false);
        open(&d);
        d.f.resolver.settle_dispute(&d.f.market_id, &Verdict::Yes);
        assert_eq!(
            status(&d),
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_escrow(&d, 0);
        assert_eq!(balance(&d, &d.disputer), 2 * BOND);
    }

    #[test]
    fn guardian_rules_invalid_market_voided() {
        let d = dispute_fixture(false);
        open(&d);
        d.f.resolver
            .settle_dispute(&d.f.market_id, &Verdict::Invalid);
        assert_eq!(status(&d), MarketStatus::Void);
        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_eq!(balance(&d, &d.disputer), 2 * BOND);
        assert_escrow(&d, 0);
    }

    #[test]
    fn settlement_and_claim_require_an_open_then_settled_dispute() {
        let d = dispute_fixture(false);
        assert_eq!(
            d.f.resolver
                .try_settle_dispute(&d.f.market_id, &Verdict::Yes),
            Err(Ok(Error::NoDispute))
        );
        open(&d);
        assert_eq!(
            d.f.resolver.try_claim_dispute_bond(&d.f.market_id),
            Err(Ok(Error::DisputeActive))
        );
        assert_eq!(
            d.f.resolver
                .try_escalation_attest(&d.f.market_id, &d.disputer, &Verdict::Yes),
            Err(Ok(Error::WrongMode))
        );
        d.f.resolver.settle_dispute(&d.f.market_id, &Verdict::Yes);
        assert_eq!(
            d.f.resolver
                .try_settle_dispute(&d.f.market_id, &Verdict::No),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn committee_escalation_reaches_threshold() {
        let d = dispute_fixture(true);
        open(&d);
        assert_eq!(
            d.f.resolver
                .try_settle_dispute(&d.f.market_id, &Verdict::Yes),
            Err(Ok(Error::WrongMode))
        );
        d.f.resolver
            .escalation_attest(&d.f.market_id, &d.members[0], &Verdict::Yes);
        d.f.resolver
            .escalation_attest(&d.f.market_id, &d.members[1], &Verdict::No);
        assert_eq!(status(&d), MarketStatus::Open);
        d.f.resolver
            .escalation_attest(&d.f.market_id, &d.members[2], &Verdict::Yes);
        assert_eq!(
            status(&d),
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_eq!(balance(&d, &d.disputer), 2 * BOND);
        assert_escrow(&d, 0);
    }

    #[test]
    fn non_member_cannot_escalation_attest() {
        let d = dispute_fixture(true);
        open(&d);
        assert_eq!(
            d.f.resolver
                .try_escalation_attest(&d.f.market_id, &d.f.signer_a, &Verdict::No),
            Err(Ok(Error::NotSigner))
        );
    }

    #[test]
    fn member_cannot_vote_twice() {
        let d = dispute_fixture(true);
        open(&d);
        d.f.resolver
            .escalation_attest(&d.f.market_id, &d.members[0], &Verdict::No);
        assert_eq!(
            d.f.resolver
                .try_escalation_attest(&d.f.market_id, &d.members[0], &Verdict::Yes),
            Err(Ok(Error::AlreadyAttested))
        );
        assert_eq!(status(&d), MarketStatus::Open);
    }

    #[test]
    fn committee_vote_needs_an_open_dispute() {
        let d = dispute_fixture(true);
        assert_eq!(
            d.f.resolver
                .try_escalation_attest(&d.f.market_id, &d.members[0], &Verdict::No),
            Err(Ok(Error::NoDispute))
        );
    }

    #[test]
    fn escalation_timeout_voids_and_refunds() {
        let d = dispute_fixture(false);
        d.f.env.ledger().set_timestamp(2_050);
        open(&d);
        d.f.env.ledger().set_timestamp(3_049);
        assert_eq!(
            d.f.resolver.try_expire_dispute(&d.f.market_id),
            Err(Ok(Error::DeadlineNotReached))
        );
        d.f.env.ledger().set_timestamp(3_050);
        d.f.env.set_auths(&[]);
        d.f.resolver.expire_dispute(&d.f.market_id);
        assert_eq!(status(&d), MarketStatus::Void);
        assert_eq!(
            d.f.resolver.state(&d.f.market_id),
            ResolutionState::Finalized
        );
        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_eq!(balance(&d, &d.disputer), 2 * BOND);
        assert_escrow(&d, 0);
    }

    #[test]
    fn attest_blocked_while_disputed() {
        let d = dispute_fixture(false);
        open(&d);
        assert_eq!(
            d.f.resolver
                .try_attest(&d.f.market_id, &d.f.signer_a, &AttestedOutcome::Yes),
            Err(Ok(Error::DisputeActive))
        );
    }

    #[test]
    fn cancel_proposal_blocked_while_disputed() {
        let d = dispute_fixture(false);
        open(&d);
        assert_eq!(
            d.f.resolver
                .try_cancel_proposal(&d.f.market_id, &GuardianReason::DisputeUpheld),
            Err(Ok(Error::DisputeActive))
        );
    }

    #[test]
    fn expire_market_blocked_while_disputed() {
        let d = dispute_fixture(false);
        open(&d);
        d.f.env.ledger().set_timestamp(DEADLINE);
        assert_eq!(
            d.f.resolver.try_expire_market(&d.f.market_id),
            Err(Ok(Error::DisputeActive))
        );
    }

    #[test]
    fn guardian_void_while_disputed_refunds_bond() {
        let d = dispute_fixture(false);
        open(&d);
        d.f.resolver
            .guardian_void_market(&d.f.market_id, &GuardianReason::DisputeUpheld);
        assert_eq!(status(&d), MarketStatus::Void);
        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_eq!(balance(&d, &d.disputer), 2 * BOND);
        assert_escrow(&d, 0);
    }

    #[test]
    fn undisputed_disputable_market_finalizes_normally() {
        let d = dispute_fixture(false);
        d.f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            d.f.resolver.finalize_signers(&d.f.market_id),
            AttestedOutcome::No
        );
        assert_escrow(&d, 0);
    }

    #[test]
    fn wrong_caller_cannot_settle_dispute() {
        let d = dispute_fixture(false);
        open(&d);
        let intruder = Address::generate(&d.f.env);
        d.f.env.set_auths(&[]);
        assert!(d
            .f
            .resolver
            .mock_auths(&[MockAuth {
                address: &intruder,
                invoke: &MockAuthInvoke {
                    contract: &d.f.resolver_id,
                    fn_name: "settle_dispute",
                    args: (d.f.market_id, Verdict::No).into_val(&d.f.env),
                    sub_invokes: &[],
                }
            }])
            .try_settle_dispute(&d.f.market_id, &Verdict::No)
            .is_err());

        // Admin auth for this exact call succeeds.
        d.f.resolver
            .mock_auths(&[MockAuth {
                address: &d.f.admin,
                invoke: &MockAuthInvoke {
                    contract: &d.f.resolver_id,
                    fn_name: "settle_dispute",
                    args: (d.f.market_id, Verdict::No).into_val(&d.f.env),
                    sub_invokes: &[],
                },
            }])
            .settle_dispute(&d.f.market_id, &Verdict::No);
        assert_eq!(status(&d), MarketStatus::Resolved(market_core::Outcome::No));
    }

    #[test]
    fn wrong_caller_cannot_vote_or_dispute_for_someone_else() {
        let d = dispute_fixture(true);
        let intruder = Address::generate(&d.f.env);
        d.f.env.set_auths(&[]);
        assert!(d
            .f
            .resolver
            .mock_auths(&[MockAuth {
                address: &intruder,
                invoke: &MockAuthInvoke {
                    contract: &d.f.resolver_id,
                    fn_name: "dispute",
                    args: (d.f.market_id, d.disputer.clone(), None::<Outcome>).into_val(&d.f.env),
                    sub_invokes: &[],
                },
            }])
            .try_dispute(&d.f.market_id, &d.disputer, &None)
            .is_err());
        assert_escrow(&d, 0);

        d.f.env.mock_all_auths();
        open(&d);
        d.f.env.set_auths(&[]);
        assert!(d
            .f
            .resolver
            .mock_auths(&[MockAuth {
                address: &intruder,
                invoke: &MockAuthInvoke {
                    contract: &d.f.resolver_id,
                    fn_name: "escalation_attest",
                    args: (d.f.market_id, d.members[0].clone(), Verdict::Yes).into_val(&d.f.env),
                    sub_invokes: &[],
                },
            }])
            .try_escalation_attest(&d.f.market_id, &d.members[0], &Verdict::Yes)
            .is_err());
    }

    #[test]
    fn register_disputable_validates_config() {
        // A fresh market, so validation (which precedes the commitment check)
        // is what rejects each config.
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let env = &f.env;
        let outsider = Address::generate(env);
        let valid = DisputableSignerConfig {
            signers: Vec::from_array(env, [f.signer_a.clone(), f.signer_b.clone()]),
            threshold: 2,
            dispute_window: 100,
            dispute_bond: BOND,
            escalation: Escalation::Guardian,
            escalation_timeout: 1_000,
        };
        let committee =
            |members: &[Address], k: u32| Escalation::Committee(Vec::from_slice(env, members), k);
        let with = |change: &dyn Fn(&mut DisputableSignerConfig)| {
            let mut cfg = valid.clone();
            change(&mut cfg);
            cfg
        };
        for invalid in [
            with(&|c| c.dispute_bond = 0),
            with(&|c| c.escalation_timeout = 0),
            with(&|c| c.dispute_window = 0),
            with(&|c| c.threshold = 3),
            with(&|c| c.escalation = committee(&[], 1)),
            with(&|c| c.escalation = committee(core::slice::from_ref(&outsider), 2)),
            // Overlaps the proposing signers.
            with(&|c| c.escalation = committee(core::slice::from_ref(&f.signer_a), 1)),
            with(&|c| c.escalation = committee(&[outsider.clone(), outsider.clone()], 2)),
        ] {
            assert_eq!(
                f.resolver
                    .try_register_disputable_spec(&f.market_id, &invalid),
                Err(Ok(Error::InvalidConfig))
            );
        }
        assert_eq!(
            f.resolver
                .try_register_disputable_spec(&f.market_id, &valid),
            Err(Ok(Error::SpecHashMismatch))
        );
    }

    #[test]
    fn wrong_caller_cannot_use_guardian_functions() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let not_admin = Address::generate(&f.env);
        f.env.set_auths(&[]);
        assert!(f
            .resolver
            .mock_auths(&[MockAuth {
                address: &not_admin,
                invoke: &MockAuthInvoke {
                    contract: &f.resolver_id,
                    fn_name: "guardian_void_market",
                    args: (f.market_id, GuardianReason::UnrevealedSpec).into_val(&f.env),
                    sub_invokes: &[],
                },
            }])
            .try_guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec)
            .is_err());
        let _ = f.admin;
    }

    // ---- close-time-aware storage TTL (issue #16) --------------------------
    //
    // These helpers read back a live entry's remaining TTL so the tests can
    // prove a tally/instance survives an idle gap longer than the fixed
    // `BUMP_TO` (60-day) default and therefore needed the write-time
    // `ttl::market_target` extension, not just `Self::persist`'s bump. After
    // the `AttestedOutcome` migration (ADR 0003) the live tally is `CountV2`.

    fn advance_ledgers(env: &Env, secs: u64) {
        assert_eq!(secs % ttl::LEDGER_SECS, 0);
        env.ledger()
            .set_sequence_number(env.ledger().sequence() + (secs / ttl::LEDGER_SECS) as u32);
        env.ledger().set_timestamp(env.ledger().timestamp() + secs);
    }

    fn persistent_ttl(env: &Env, contract: &Address, key: &DataKey) -> u32 {
        env.as_contract(contract, || env.storage().persistent().get_ttl(key))
    }

    fn instance_ttl(env: &Env, contract: &Address) -> u32 {
        env.as_contract(contract, || env.storage().instance().get_ttl())
    }

    #[test]
    fn signer_vote_entries_survive_dispute_period() {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        f.env.ledger().set_max_entry_ttl(3_110_400);
        f.env.ledger().set_min_persistent_entry_ttl(4_096);
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);

        // 61 days of silence — past the old 60-day cap and past any default
        // persistent TTL. Without the write-time extension the tally would be
        // archived here and the second attest would read `Count` == 0.
        advance_ledgers(&f.env, 61 * ttl::DAY_SECS);
        let count_key = DataKey::CountV2(f.market_id, AttestedOutcome::No);
        assert!(
            persistent_ttl(&f.env, &f.resolver_id, &count_key) > 0,
            "vote tally archived during the dispute period"
        );

        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);
        let count: Option<u32> = f.env.as_contract(&f.resolver_id, || {
            f.env.storage().persistent().get(&count_key)
        });
        assert_eq!(count, Some(2), "tally silently reset after archival");

        f.env
            .ledger()
            .set_timestamp(f.env.ledger().timestamp() + 200);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::No
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::No)
        );
    }

    #[test]
    fn instance_survives_after_long_idle() {
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        f.env.ledger().set_max_entry_ttl(3_110_400);
        f.env.ledger().set_min_persistent_entry_ttl(4_096);
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        assert_eq!(instance_ttl(&f.env, &f.resolver_id), ttl::INSTANCE_TARGET);

        // 25 days idle drains the instance TTL below the 7-day threshold...
        advance_ledgers(&f.env, 25 * ttl::DAY_SECS);
        assert!(instance_ttl(&f.env, &f.resolver_id) < ttl::INSTANCE_THRESHOLD);

        // ...and the next entrypoint call re-extends it.
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        assert_eq!(instance_ttl(&f.env, &f.resolver_id), ttl::INSTANCE_TARGET);
    }

    /// Finding of `fuzz_resolver_spec_decode` (issue #278): a `Signers` rule
    /// listing the same address twice passes `validate_rule` with a
    /// threshold only reachable by counting that address twice, but
    /// `record_attestation` dedups per address, so the market can never
    /// reach quorum. Not fixed here (the issue keeps fixes in separate PRs):
    /// tracked by this ignored regression test and the fuzz allow-list entry
    /// `dup-signers` (fuzz/README.md). Un-ignore with the fix.
    #[test]
    #[ignore = "tracked finding dup-signers (#278): validate_rule accepts duplicate signer addresses"]
    fn signers_rule_rejects_duplicate_addresses() {
        let f = fixture(|env, _r, a, _b| {
            ResolutionSpec::Signers(SignerConfig {
                signers: Vec::from_array(env, [a.clone(), a.clone()]),
                threshold: 2,
                dispute_window: 100,
            })
        });
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        assert_eq!(
            f.resolver.try_register_signer_spec(&f.market_id, &spec),
            Err(Ok(Error::InvalidConfig))
        );
    }

    #[test]
    fn bump_market_entries_skips_missing_keys() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        f.env.ledger().set_max_entry_ttl(3_110_400);
        f.env.ledger().set_min_persistent_entry_ttl(4_096);
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &spec);

        // Price and State exist; Signers, Proposal and both Counts do not.
        // The sweep must skip absent keys — `extend_ttl` traps on them.
        f.env.as_contract(&f.resolver_id, || {
            Resolver::bump_market_entries(&f.env, f.market_id, 2_000);
        });

        let horizon_ledgers = (ttl::SETTLEMENT_HORIZON_SECS / ttl::LEDGER_SECS) as u32;
        assert!(
            persistent_ttl(&f.env, &f.resolver_id, &DataKey::Price(f.market_id)) >= horizon_ledgers
        );
        assert!(
            persistent_ttl(&f.env, &f.resolver_id, &DataKey::State(f.market_id)) >= horizon_ledgers
        );
        assert!(!f.env.as_contract(&f.resolver_id, || f
            .env
            .storage()
            .persistent()
            .has(&DataKey::Signers(f.market_id))));
    }

    // ----- Invalid attestations (committee voids) -------------------------

    fn attest_both(f: &Fixture, outcome: AttestedOutcome) {
        f.resolver.attest(&f.market_id, &f.signer_a, &outcome);
        f.resolver.attest(&f.market_id, &f.signer_b, &outcome);
    }

    fn stored_proposal(f: &Fixture) -> Option<SignerProposalV2> {
        f.env.as_contract(&f.resolver_id, || {
            Resolver::load_proposal(&f.env, f.market_id)
        })
    }

    #[test]
    fn invalid_attestations_void_market_after_dispute_window() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Invalid);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Invalid
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Void
        );
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
    }

    #[test]
    fn invalid_cannot_be_attested_before_close_time() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(1_999);
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::Invalid),
            Err(Ok(Error::MarketNotClosed))
        );
        assert_eq!(stored_proposal(&f), None);
        f.env.as_contract(&f.resolver_id, || {
            assert_eq!(
                Resolver::attestation_count(&f.env, f.market_id, AttestedOutcome::Invalid),
                0
            );
        });
        // So `void_market`, which has no close-time guard, is unreachable
        // before close through the committee path.
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Open
        );
    }

    #[test]
    fn split_vote_invalid_overrides_yes_proposal_and_restarts_window() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        assert_eq!(
            stored_proposal(&f),
            Some(SignerProposalV2 {
                outcome: AttestedOutcome::Yes,
                proposed_at: 2_000
            })
        );

        f.env.ledger().set_timestamp(2_050);
        attest_both(&f, AttestedOutcome::Invalid);
        assert_eq!(
            stored_proposal(&f),
            Some(SignerProposalV2 {
                outcome: AttestedOutcome::Invalid,
                proposed_at: 2_050
            })
        );
        // The Yes window would have closed at 2_100; Invalid's runs to 2_150.
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_150);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Invalid
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Void
        );
    }

    #[test]
    fn yes_quorum_never_replaces_an_invalid_proposal() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Invalid);
        f.env.ledger().set_timestamp(2_050);
        attest_both(&f, AttestedOutcome::Yes);
        assert_eq!(
            stored_proposal(&f).map(|p| (p.outcome, p.proposed_at)),
            Some((AttestedOutcome::Invalid, 2_000))
        );
    }

    #[test]
    fn guardian_cancel_of_invalid_proposal_then_yes_finalizes() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Invalid);
        f.resolver
            .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);
        assert_eq!(stored_proposal(&f), None);

        f.env.ledger().set_timestamp(2_010);
        attest_both(&f, AttestedOutcome::Yes);
        f.env.ledger().set_timestamp(2_110);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
    }

    /// Documents existing behaviour, extended to `Invalid`: dedupe is per
    /// `(outcome, signer)`, so one signer can back several outcomes.
    #[test]
    fn signer_can_attest_invalid_and_yes_independently_documented_behavior() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Invalid);
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::Invalid),
            Err(Ok(Error::AlreadyAttested))
        );
        f.env.as_contract(&f.resolver_id, || {
            for outcome in [AttestedOutcome::Yes, AttestedOutcome::Invalid] {
                assert_eq!(Resolver::attestation_count(&f.env, f.market_id, outcome), 1);
            }
        });
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
    }

    #[test]
    fn legacy_count_and_attestation_keys_are_read_and_migrated() {
        let f = signer_fixture();
        let storage = || f.env.storage().persistent();
        f.env.as_contract(&f.resolver_id, || {
            storage().set(&DataKey::Count(f.market_id, Outcome::Yes), &1u32);
            storage().set(
                &DataKey::Attestation(f.market_id, Outcome::Yes, f.signer_a.clone()),
                &true,
            );
        });
        f.env.ledger().set_timestamp(2_000);
        // The legacy dedupe flag still applies.
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes),
            Err(Ok(Error::AlreadyAttested))
        );
        // signer_b's vote plus the legacy one reaches the threshold of 2.
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::Yes);
        f.env.as_contract(&f.resolver_id, || {
            assert_eq!(
                storage().get::<_, u32>(&DataKey::CountV2(f.market_id, AttestedOutcome::Yes)),
                Some(2)
            );
            assert!(!storage().has(&DataKey::Count(f.market_id, Outcome::Yes)));
        });
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    fn legacy_keys_not_double_counted_after_migration() {
        let f = signer_fixture();
        f.env.as_contract(&f.resolver_id, || {
            f.env
                .storage()
                .persistent()
                .set(&DataKey::Count(f.market_id, Outcome::No), &1u32);
        });
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
        // Further writes for other outcomes leave the migrated count alone.
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Invalid);
        f.env.as_contract(&f.resolver_id, || {
            assert_eq!(
                Resolver::attestation_count(&f.env, f.market_id, AttestedOutcome::No),
                2
            );
            assert_eq!(
                Resolver::attestation_count(&f.env, f.market_id, AttestedOutcome::Invalid),
                1
            );
        });
    }

    #[test]
    fn legacy_proposal_is_finalized_through_fallback() {
        let f = signer_fixture();
        f.env.as_contract(&f.resolver_id, || {
            let storage = f.env.storage().persistent();
            storage.set(&DataKey::Count(f.market_id, Outcome::No), &2u32);
            storage.set(
                &DataKey::Proposal(f.market_id),
                &SignerProposal {
                    outcome: Outcome::No,
                    proposed_at: 2_000,
                },
            );
        });
        f.env.ledger().set_timestamp(2_050);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::No
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::No)
        );
    }

    #[test]
    fn committee_voided_event_emitted() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Invalid);
        f.resolver
            .attest(&f.market_id, &f.signer_b, &AttestedOutcome::Invalid);
        assert_eq!(
            f.env.events().all().filter_by_contract(&f.resolver_id),
            [
                soroban_sdk::Event::to_xdr(
                    &Attested {
                        market_id: f.market_id,
                        signer: f.signer_b.clone(),
                        outcome: AttestedOutcome::Invalid,
                        trace_id: None,
                        count: 2,
                    },
                    &f.env,
                    &f.resolver_id
                ),
                soroban_sdk::Event::to_xdr(
                    &ResolutionProposedV2 {
                        market_id: f.market_id,
                        outcome: AttestedOutcome::Invalid,
                        proposed_at: 2_000,
                    },
                    &f.env,
                    &f.resolver_id
                ),
            ]
        );

        f.env.ledger().set_timestamp(2_100);
        f.resolver.finalize_signers(&f.market_id);
        assert_eq!(
            f.env.events().all().filter_by_contract(&f.resolver_id),
            [
                soroban_sdk::Event::to_xdr(
                    &CommitteeVoided {
                        market_id: f.market_id,
                        finalized_at: 2_100,
                        invalid_count: 2,
                    },
                    &f.env,
                    &f.resolver_id
                ),
                soroban_sdk::Event::to_xdr(
                    &ResolutionFinalizedV2 {
                        market_id: f.market_id,
                        outcome: AttestedOutcome::Invalid,
                        finalized_at: 2_100,
                    },
                    &f.env,
                    &f.resolver_id
                ),
            ]
        );
    }

    #[test]
    fn price_mode_market_rejects_attest() {
        let f = price_fixture(2_500, 1_999);
        f.env.ledger().set_timestamp(2_000);
        for outcome in [AttestedOutcome::Yes, AttestedOutcome::Invalid] {
            assert_eq!(
                f.resolver.try_attest(&f.market_id, &f.signer_a, &outcome),
                Err(Ok(Error::MarketNotConfigured))
            );
        }
    }

    #[test]
    fn dispute_of_invalid_proposal_must_name_an_outcome_and_invalid_ruling_upholds() {
        let d = dispute_fixture(false);
        // dispute_fixture proposes No; replace it with an Invalid proposal.
        d.f.resolver
            .attest(&d.f.market_id, &d.f.signer_a, &AttestedOutcome::Invalid);
        d.f.resolver
            .attest(&d.f.market_id, &d.f.signer_b, &AttestedOutcome::Invalid);
        assert_eq!(
            d.f.resolver.try_dispute(&d.f.market_id, &d.disputer, &None),
            Err(Ok(Error::InvalidConfig))
        );
        open(&d);
        let treasury = d.f.market_core.get_config().treasury;
        d.f.resolver
            .settle_dispute(&d.f.market_id, &Verdict::Invalid);
        assert_eq!(status(&d), MarketStatus::Void);
        d.f.resolver.claim_dispute_bond(&d.f.market_id);
        assert_eq!(balance(&d, &treasury), BOND);
    }

    // ----- price snapshots (oracle history retention) ---------------------

    /// SEP-40 feed with bounded history: `price(ts)` returns the newest
    /// record at or before `ts`, but only among the last `retention` pushed.
    /// Models Reflector's retention window (issue #26's snapshots work); the
    /// record grid is 10 s.
    #[contract]
    struct RetentionReflector;

    #[contractimpl]
    impl RetentionReflector {
        pub fn push(env: Env, price: i128, timestamp: u64) {
            let mut history: Vec<PriceData> = env
                .storage()
                .instance()
                .get(&0u32)
                .unwrap_or(Vec::new(&env));
            history.push_back(PriceData { price, timestamp });
            env.storage().instance().set(&0u32, &history);
        }

        pub fn set_retention(env: Env, n: u32) {
            env.storage().instance().set(&1u32, &n);
        }

        pub fn decimals(env: Env) -> u32 {
            let _ = env;
            14
        }

        pub fn resolution(env: Env) -> u32 {
            let _ = env;
            10
        }

        pub fn lastprice(env: Env, _asset: OracleAsset) -> Option<PriceData> {
            let history: Vec<PriceData> = env
                .storage()
                .instance()
                .get(&0u32)
                .unwrap_or(Vec::new(&env));
            if history.is_empty() {
                None
            } else {
                history.get(history.len() - 1)
            }
        }

        pub fn price(env: Env, _asset: OracleAsset, timestamp: u64) -> Option<PriceData> {
            let history: Vec<PriceData> = env
                .storage()
                .instance()
                .get(&0u32)
                .unwrap_or(Vec::new(&env));
            let retention: u32 = env.storage().instance().get(&1u32).unwrap_or(u32::MAX);
            let oldest = history.len().saturating_sub(retention);
            (oldest..history.len())
                .rev()
                .map(|i| history.get_unchecked(i))
                .find(|record| record.timestamp <= timestamp)
        }
    }

    /// A revealed price market (threshold 2_000 Above, max_staleness 10,
    /// close 2_000) on a `RetentionReflector` keeping 3 records, at t = 2_001.
    fn retention_fixture() -> (Fixture, RetentionReflectorClient<'static>) {
        let f = fixture(|env, _r, _a, _b| {
            let feed = env.register(RetentionReflector, ());
            ResolutionSpec::Price(price_spec(env, &feed))
        });
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &spec);
        let feed = RetentionReflectorClient::new(&f.env, &spec.reflector);
        feed.set_retention(&3);
        f.env.ledger().set_timestamp(2_001);
        (f, feed)
    }

    fn age_out(feed: &RetentionReflectorClient) {
        for ts in [2_010_u64, 2_020, 2_030] {
            feed.push(&1_000, &ts);
        }
    }

    fn last_price_resolution(f: &Fixture) -> PriceResolutionV2 {
        use soroban_sdk::{xdr, TryFromVal};
        let events = f.env.events().all().filter_by_contract(&f.resolver_id);
        let last = events.events().last().unwrap().clone();
        let xdr::ContractEventBody::V0(body) = last.body;
        let data = soroban_sdk::Val::try_from_val(&f.env, &body.data).unwrap();
        let map: soroban_sdk::Map<Symbol, soroban_sdk::Val> =
            soroban_sdk::Map::try_from_val(&f.env, &data).unwrap();
        let get = |name: &str| map.get(Symbol::new(&f.env, name)).unwrap();
        PriceResolutionV2 {
            market_id: f.market_id,
            price: i128::try_from_val(&f.env, &get("price")).unwrap(),
            price_timestamp: u64::try_from_val(&f.env, &get("price_timestamp")).unwrap(),
            outcome: Outcome::try_from_val(&f.env, &get("outcome")).unwrap(),
            from_snapshot: bool::try_from_val(&f.env, &get("from_snapshot")).unwrap(),
        }
    }

    #[test]
    fn snapshot_then_resolve_after_retention_expired() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.snapshot_price(&f.market_id, &caller),
            PriceData {
                price: 2_500,
                timestamp: 2_000
            }
        );
        assert_eq!(
            f.env.events().all().filter_by_contract(&f.resolver_id),
            [soroban_sdk::Event::to_xdr(
                &PriceSnapshotted {
                    market_id: f.market_id,
                    price: 2_500,
                    price_timestamp: 2_000,
                    taken_by: caller.clone(),
                },
                &f.env,
                &f.resolver_id
            )]
        );
        let stored = f.resolver.snapshot(&f.market_id).unwrap();
        assert_eq!((stored.taken_at, stored.taken_by), (2_001, caller));

        age_out(&feed);
        let asset = OracleAsset::Other(Symbol::new(&f.env, "XLM"));
        assert_eq!(feed.price(&asset, &2_000), None);

        f.env.ledger().set_timestamp(2_040);
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
        assert!(last_price_resolution(&f).from_snapshot);
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
    }

    #[test]
    fn resolve_without_snapshot_uses_live_read() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
        assert_eq!(
            last_price_resolution(&f),
            PriceResolutionV2 {
                market_id: f.market_id,
                price: 2_500,
                price_timestamp: 2_000,
                outcome: Outcome::Yes,
                from_snapshot: false,
            }
        );
    }

    #[test]
    fn resolve_without_snapshot_after_retention_fails_stale() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        age_out(&feed);
        // Issue #26: the aligned lookup finds no record on the grid within
        // `max_staleness`, so exhaustion is `StalePrice` (a live-but-empty
        // window), not `PriceUnavailable` (which now means a trapping feed).
        assert_eq!(
            f.resolver.try_resolve_price(&f.market_id),
            Err(Ok(Error::StalePrice))
        );
    }

    #[test]
    fn snapshot_after_retention_fails_and_stores_nothing() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        age_out(&feed);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::StalePrice))
        );
        assert_eq!(f.resolver.snapshot(&f.market_id), None);
    }

    #[test]
    fn snapshot_rejects_stale_price_and_stores_nothing() {
        let (f, feed) = retention_fixture();
        // 11s before close with max_staleness 10.
        feed.push(&2_500, &1_989);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::StalePrice))
        );
        assert_eq!(f.resolver.snapshot(&f.market_id), None);
    }

    #[test]
    fn second_snapshot_rejected_snapshot_exists() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        let caller = Address::generate(&f.env);
        f.resolver.snapshot_price(&f.market_id, &caller);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::SnapshotExists))
        );
    }

    #[test]
    fn snapshot_before_close_rejected() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &1_999);
        f.env.ledger().set_timestamp(1_999);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::MarketNotClosed))
        );
    }

    #[test]
    fn snapshot_on_signer_market_rejected_wrong_mode() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::WrongMode))
        );
        let unrevealed =
            fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        unrevealed.env.ledger().set_timestamp(2_000);
        assert_eq!(
            unrevealed
                .resolver
                .try_snapshot_price(&unrevealed.market_id, &Address::generate(&unrevealed.env)),
            Err(Ok(Error::MarketNotConfigured))
        );
    }

    #[test]
    fn snapshot_after_finalize_rejected() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        f.resolver.resolve_price(&f.market_id);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    #[test]
    fn snapshot_boundary_equal_max_staleness_accepted() {
        let (f, feed) = retention_fixture();
        // Exactly max_staleness (10s) before close: accepted (`>` comparison).
        feed.push(&2_000, &1_990);
        let caller = Address::generate(&f.env);
        f.resolver.snapshot_price(&f.market_id, &caller);
        age_out(&feed);
        // 2_000 is not Above the 2_000 threshold.
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::No);
    }

    #[test]
    fn snapshot_with_trapping_oracle_is_price_unavailable() {
        // `a` has no contract deployed, so the feed call fails in the host.
        let f = fixture(|env, _reflector, a, _b| ResolutionSpec::Price(price_spec(env, a)));
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::PriceUnavailable))
        );
    }

    #[test]
    fn snapshot_blocks_oracle_unavailable_void_and_expiry_resolves_from_it() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        let caller = Address::generate(&f.env);
        f.resolver.snapshot_price(&f.market_id, &caller);
        age_out(&feed);

        f.env.ledger().set_timestamp(2_000 + ORACLE_GRACE_SECS);
        assert_eq!(
            f.resolver
                .try_guardian_void_market(&f.market_id, &GuardianReason::OracleUnavailable),
            Err(Ok(Error::GuardianNotAllowed))
        );
        f.env.ledger().set_timestamp(DEADLINE);
        f.resolver.expire_market(&f.market_id);
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
    }

    #[test]
    fn snapshot_requires_caller_auth() {
        let (f, feed) = retention_fixture();
        feed.push(&2_500, &2_000);
        let caller = Address::generate(&f.env);
        f.env.set_auths(&[]);
        assert!(f
            .resolver
            .try_snapshot_price(&f.market_id, &caller)
            .is_err());
        assert_eq!(f.resolver.snapshot(&f.market_id), None);
    }
    #[test]
    fn two_step_admin_transfer() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let new_admin = Address::generate(&f.env);
        assert_eq!(f.resolver.admin(), f.admin);
        assert_eq!(f.resolver.pending_admin(), None);

        f.resolver.propose_admin(&new_admin);
        assert_eq!(
            f.resolver.pending_admin().map(|p| p.address),
            Some(new_admin.clone())
        );
        f.resolver.accept_admin();
        assert_eq!(f.resolver.admin(), new_admin);
        assert_eq!(f.resolver.pending_admin(), None);
    }

    #[test]
    fn admin_transfer_can_be_cancelled() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let new_admin = Address::generate(&f.env);
        f.resolver.propose_admin(&new_admin);
        f.resolver.cancel_admin_transfer();
        assert_eq!(f.resolver.pending_admin(), None);
        assert_eq!(
            f.resolver.try_accept_admin(),
            Err(Ok(Error::NoPendingAdmin))
        );
    }

    #[test]
    fn expired_admin_transfer_cannot_be_accepted() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let new_admin = Address::generate(&f.env);
        f.resolver.propose_admin(&new_admin);
        f.env
            .ledger()
            .set_timestamp(f.env.ledger().timestamp() + ADMIN_PROPOSAL_TTL_SECS + 1);
        assert_eq!(
            f.resolver.try_accept_admin(),
            Err(Ok(Error::PendingAdminExpired))
        );
        // The expired record stays visible so operators can inspect/clear it.
        assert!(f
            .resolver
            .pending_admin()
            .map(|p| p.expires_at < f.env.ledger().timestamp())
            .unwrap_or(false));
    }

    #[test]
    fn wrong_caller_cannot_accept_admin() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let new_admin = Address::generate(&f.env);
        f.resolver.propose_admin(&new_admin);
        // `accept_admin` must be called by the *proposed* admin; a bystander
        // cannot usher it in.
        let bystander = Address::generate(&f.env);
        f.env.set_auths(&[]);
        assert!(f
            .resolver
            .mock_auths(&[MockAuth {
                address: &bystander,
                invoke: &MockAuthInvoke {
                    contract: &f.resolver_id,
                    fn_name: "accept_admin",
                    args: ().into_val(&f.env),
                    sub_invokes: &[],
                },
            }])
            .try_accept_admin()
            .is_err());
        assert_eq!(f.resolver.admin(), f.admin);
    }

    #[test]
    fn wrong_caller_cannot_propose_or_cancel_admin() {
        let f = fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
        let new_admin = Address::generate(&f.env);
        f.env.set_auths(&[]);
        assert!(f
            .resolver
            .mock_auths(&[MockAuth {
                address: &f.signer_a,
                invoke: &MockAuthInvoke {
                    contract: &f.resolver_id,
                    fn_name: "propose_admin",
                    args: (new_admin.clone(),).into_val(&f.env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_admin(&new_admin)
            .is_err());
        assert!(f
            .resolver
            .mock_auths(&[MockAuth {
                address: &f.signer_a,
                invoke: &MockAuthInvoke {
                    contract: &f.resolver_id,
                    fn_name: "cancel_admin_transfer",
                    args: ().into_val(&f.env),
                    sub_invokes: &[],
                },
            }])
            .try_cancel_admin_transfer()
            .is_err());
    }

    // ---- model_trace_*: conformance replays of docs/formal/resolver.tla ----
    //
    // Each test replays a trace produced by TLC (see docs/formal/README.md
    // for the config that yields it) against the real contracts. The fixture
    // has 2 signers, threshold 2, dispute window 100, close_time 2_000.

    fn market_status(f: &Fixture) -> MarketStatus {
        f.market_core.get_market(&f.market_id).status
    }

    /// resolver.cfg happy path: RegisterSigners, Tick, Attest, Attest,
    /// Tick x W, Finalize.
    #[test]
    fn model_trace_signers_happy_path_yes() {
        let f = signer_fixture();
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::SignersPending
        );
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        assert_eq!(market_status(&f), MarketStatus::Open);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
        assert_eq!(
            market_status(&f),
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
        // FinalImpliesClosed + AtMostOnceFinal: nothing can change it again.
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::No),
            Err(Ok(Error::AlreadyFinalized))
        );
        assert!(f.resolver.try_finalize_signers(&f.market_id).is_err());
        assert_eq!(
            market_status(&f),
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
    }

    /// resolver.cfg happy path in price mode: RegisterPrice, Tick, ResolvePrice.
    /// Price mode never enters `SignersPending`.
    #[test]
    fn model_trace_price_happy_path_yes() {
        let f = price_fixture(2_500, 1_999);
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::Unconfigured
        );
        f.env.ledger().set_timestamp(1_500);
        assert_eq!(
            f.resolver.try_resolve_price(&f.market_id),
            Err(Ok(Error::MarketNotClosed))
        );
        f.env.ledger().set_timestamp(2_000);
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
        assert_eq!(
            market_status(&f),
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
        assert_eq!(
            f.resolver.try_resolve_price(&f.market_id),
            Err(Ok(Error::AlreadyFinalized))
        );
    }

    /// resolver_cancel.cfg (NoStrandedQuorum): RegisterSigners, Tick,
    /// Attest(s1,Yes), Attest(s2,Yes), Cancel. Both signers already backed
    /// Yes, so the Yes quorum can never re-propose and `finalize_signers`
    /// reports NoProposal although quorum exists. The cancelled proposal is
    /// never finalized; the market stays open until a guardian void
    /// (SignersStalled) or expiry.
    #[test]
    fn model_trace_cancel_strands_quorum_until_stalled_void() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        f.resolver
            .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);
        assert_eq!(stored_proposal(&f), None);
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::SignersPending
        );

        // Stranded: quorum for Yes, yet nothing can re-propose it.
        f.env.ledger().set_timestamp(2_500);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::NoProposal))
        );
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes),
            Err(Ok(Error::AlreadyAttested))
        );
        assert_eq!(market_status(&f), MarketStatus::Open);

        // The recourse is the guardian's SignersStalled void, after the grace.
        assert_eq!(
            f.resolver
                .try_guardian_void_market(&f.market_id, &GuardianReason::SignersStalled),
            Err(Ok(Error::GuardianNotAllowed))
        );
        f.env.ledger().set_timestamp(2_000 + SIGNER_GRACE_SECS);
        f.resolver
            .guardian_void_market(&f.market_id, &GuardianReason::SignersStalled);
        assert_eq!(market_status(&f), MarketStatus::Void);
        assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
    }

    /// resolver_invalid.cfg (NoInvalidDisplacement), intended behaviour:
    /// an Invalid quorum displaces a pending Yes proposal and restarts the
    /// dispute window.
    #[test]
    fn model_trace_invalid_quorum_displaces_yes_and_restarts_window() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        assert_eq!(stored_proposal(&f).unwrap().outcome, AttestedOutcome::Yes);

        f.env.ledger().set_timestamp(2_050);
        attest_both(&f, AttestedOutcome::Invalid);
        let p = stored_proposal(&f).unwrap();
        assert_eq!(
            (p.outcome, p.proposed_at),
            (AttestedOutcome::Invalid, 2_050)
        );

        // The Yes window would have closed at 2_100; the restarted one has not.
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.try_finalize_signers(&f.market_id),
            Err(Ok(Error::DisputeWindowOpen))
        );
        f.env.ledger().set_timestamp(2_150);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Invalid
        );
        assert_eq!(market_status(&f), MarketStatus::Void);
    }

    /// resolver_both_outcomes.cfg (ProposalTimestampStable) refutes the
    /// suspected griefing: signers attesting the other outcome after a
    /// proposal exists neither move it nor reset `proposed_at`.
    #[test]
    fn model_trace_other_outcome_quorum_does_not_reset_window() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        f.env.ledger().set_timestamp(2_050);
        attest_both(&f, AttestedOutcome::No);
        let p = stored_proposal(&f).unwrap();
        assert_eq!((p.outcome, p.proposed_at), (AttestedOutcome::Yes, 2_000));
        f.env.ledger().set_timestamp(2_100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
        assert_eq!(
            market_status(&f),
            MarketStatus::Resolved(market_core::Outcome::Yes)
        );
    }

    /// resolver.cfg (NoResolveBeforeClose): the guardian cannot void before
    /// close_time for any reason, and no attestation can exist yet.
    #[test]
    fn model_trace_no_void_or_attestation_before_close() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(1_500);
        for reason in [
            GuardianReason::UnrevealedSpec,
            GuardianReason::OracleUnavailable,
            GuardianReason::SignersStalled,
            GuardianReason::DisputeUpheld,
        ] {
            assert_eq!(
                f.resolver.try_guardian_void_market(&f.market_id, &reason),
                Err(Ok(Error::GuardianNotAllowed))
            );
        }
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::Invalid),
            Err(Ok(Error::MarketNotClosed))
        );
        assert_eq!(market_status(&f), MarketStatus::Open);
    }

    /// resolver.cfg: a guardian void is terminal for the resolver. Later
    /// attestations fail on `AlreadyFinalized`, and `finalize_signers` on a
    /// proposal that predates the void fails inside market-core.
    #[test]
    fn model_trace_guardian_void_blocks_later_attest_and_finalize() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        f.resolver
            .guardian_void_market(&f.market_id, &GuardianReason::DisputeUpheld);
        assert_eq!(market_status(&f), MarketStatus::Void);
        assert_eq!(
            f.resolver
                .try_attest(&f.market_id, &f.signer_a, &AttestedOutcome::No),
            Err(Ok(Error::AlreadyFinalized))
        );
        f.env.ledger().set_timestamp(2_100);
        assert!(f.resolver.try_finalize_signers(&f.market_id).is_err());
        assert_eq!(market_status(&f), MarketStatus::Void);
    }

    /// resolver.cfg (Expire): expiry refuses while a quorum-backed proposal
    /// exists and voids once it is cancelled.
    #[test]
    fn model_trace_expire_blocked_by_valid_proposal() {
        let f = signer_fixture();
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::Yes);
        f.env.ledger().set_timestamp(DEADLINE);
        assert_eq!(
            f.resolver.try_expire_market(&f.market_id),
            Err(Ok(Error::ResolutionAvailable))
        );
        assert_eq!(market_status(&f), MarketStatus::Open);
    }

    /// Stand-in for "some other resolver": all market-core's wiring
    /// handshake needs from the peer is `market_core()`.
    #[contract]
    struct WiringPeer;

    #[contractimpl]
    impl WiringPeer {
        pub fn __constructor(env: Env, core: Address) {
            env.storage().instance().set(&0u32, &core);
        }

        pub fn market_core(env: Env) -> Address {
            env.storage().instance().get(&0u32).unwrap()
        }
    }

    /// resolver_bypass.cfg (ResolvedOutcomeHadThreshold fails by design):
    /// the market-core admin hands the resolver role to another contract,
    /// which resolves without this resolver's signers ever reaching quorum.
    /// A documented trust assumption (ADR 0001, 0006, 0007), not a contract
    /// bug in the resolver.
    #[test]
    fn model_trace_admin_bypass_resolves_without_threshold() {
        let f = signer_fixture();
        let peer = f.env.register(WiringPeer, (f.market_core.address.clone(),));
        f.market_core.propose_resolver(&peer);
        f.market_core.accept_resolver();

        f.env.ledger().set_timestamp(2_000);
        f.market_core
            .resolve(&f.market_id, &market_core::Outcome::No);

        assert_eq!(
            market_status(&f),
            MarketStatus::Resolved(market_core::Outcome::No)
        );
        // This resolver saw none of it: no votes, still "pending", and it
        // can no longer move the market (market-core rejects it as resolver).
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::SignersPending
        );
        f.env.as_contract(&f.resolver_id, || {
            assert_eq!(
                Resolver::attestation_count(&f.env, f.market_id, AttestedOutcome::No),
                0
            );
        });
        attest_both(&f, AttestedOutcome::Yes);
        f.env.ledger().set_timestamp(2_100);
        assert!(f.resolver.try_finalize_signers(&f.market_id).is_err());
        assert_eq!(
            market_status(&f),
            MarketStatus::Resolved(market_core::Outcome::No)
        );
    }

    /// Everything observable about market-core through a resolver scenario,
    /// as text: trading maths, final status, payouts, balances.
    fn market_core_trace() -> std::vec::Vec<std::string::String> {
        use std::format;
        let f = signer_fixture();
        let id = f.market_id;
        let creator = f.market_core.get_market(&id).creator;
        let one = 10_000_000_i128;
        let mut t = std::vec::Vec::new();
        t.push(format!(
            "price {}",
            f.market_core.get_price(&id, &market_core::Outcome::Yes)
        ));
        t.push(format!(
            "quote {}",
            f.market_core
                .quote_buy(&id, &market_core::Outcome::Yes, &(10 * one))
        ));
        t.push(format!(
            "buy {}",
            f.market_core
                .buy(&creator, &id, &market_core::Outcome::Yes, &(10 * one), &0)
        ));
        t.push(format!(
            "price {}",
            f.market_core.get_price(&id, &market_core::Outcome::Yes)
        ));
        t.push(format!(
            "sell {}",
            f.market_core.sell(
                &creator,
                &id,
                &market_core::Outcome::Yes,
                &(3 * one),
                &(100 * one)
            )
        ));
        t.push(format!(
            "pos {:?}",
            f.market_core.get_position(&id, &creator)
        ));
        f.env.ledger().set_timestamp(2_000);
        attest_both(&f, AttestedOutcome::No);
        t.push(format!("early {:?}", f.resolver.try_finalize_signers(&id)));
        f.env.ledger().set_timestamp(2_100);
        t.push(format!("finalize {:?}", f.resolver.finalize_signers(&id)));
        t.push(format!("status {:?}", f.market_core.get_market(&id).status));
        t.push(format!("again {:?}", f.resolver.try_finalize_signers(&id)));
        t.push(format!("redeem {}", f.market_core.redeem(&creator, &id)));
        t.push(format!("claim {}", f.market_core.claim_pool_remainder(&id)));
        t.push(format!("sweep {}", f.market_core.sweep_fees(&id)));
        t
    }

    /// The native registration (which coverage can see) must be a faithful
    /// stand-in for the wasm that ships, and for the vendored copy drifting
    /// from the source: identical observable behaviour, step by step.
    #[test]
    fn native_and_wasm_market_core_agree() {
        let wasm = with_market_core(McImpl::Wasm, market_core_trace);
        let native = with_market_core(McImpl::Native, market_core_trace);
        assert_eq!(wasm, native);
        assert!(wasm.len() > 10, "{wasm:?}");
    }

    both_modes!(
        price_mode_resolves_from_historical_reflector_price,
        signer_mode_requires_threshold_and_waits_for_dispute_window,
        invalid_attestations_void_market_after_dispute_window,
        guardian_cancel_of_invalid_proposal_then_yes_finalizes,
        expire_voids_signer_market_once_proposal_is_cancelled,
        attest_rejected_after_expiry,
        guardian_void_rejected_after_expiry,
        cancel_proposal_blocked_while_disputed,
        guardian_void_while_disputed_refunds_bond,
        model_trace_signers_happy_path_yes,
        model_trace_price_happy_path_yes,
        model_trace_cancel_strands_quorum_until_stalled_void,
        model_trace_invalid_quorum_displaces_yes_and_restarts_window,
        model_trace_other_outcome_quorum_does_not_reset_window,
        model_trace_no_void_or_attestation_before_close,
        model_trace_guardian_void_blocks_later_attest_and_finalize,
        model_trace_expire_blocked_by_valid_proposal,
        model_trace_admin_bypass_resolves_without_threshold,
    );

    // ----- spec_kind / trade_status (#273) ----------------------------------

    #[test]
    fn spec_kind_none_before_reveal() {
        // A market whose spec is committed to but not yet revealed.
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::None);
        // An id that does not exist is also None, never a panic.
        assert_eq!(f.resolver.spec_kind(&9_999), SpecKind::None);
        let t = f.resolver.trade_status(&f.market_id);
        assert_eq!(t.spec, SpecKind::None);
        assert_eq!(t.state, ResolutionState::Unconfigured);
        assert!(!t.open_proposal);
        assert_eq!(t.close_time, 2_000);
        assert_eq!(t.deadline, 2_000 + RESOLUTION_GRACE_SECS);
    }

    #[test]
    fn trade_status_of_an_unknown_market_is_an_error_not_a_panic() {
        let f = signer_fixture();
        assert!(f.resolver.try_trade_status(&9_999).is_err());
    }

    #[test]
    fn spec_kind_for_each_register_path() {
        // Signers: state() moves to SignersPending on reveal.
        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::None);
        f.resolver.register_signer_spec(&f.market_id, &spec);
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::SignersPending
        );
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::Signers);

        // Price: state() stays Unconfigured after the reveal, which is exactly
        // why spec_kind exists.
        let f = fixture(|env, r, _a, _b| ResolutionSpec::Price(price_spec(env, r)));
        let ResolutionSpec::Price(spec) = f.spec.clone() else {
            unreachable!()
        };
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::None);
        f.resolver.register_price_spec(&f.market_id, &spec);
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::Unconfigured
        );
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::Price);

        // Disputable.
        let d = dispute_fixture(false);
        assert_eq!(d.f.resolver.spec_kind(&d.f.market_id), SpecKind::Disputable);

        // Weighted keys.
        let w = weighted_fixture();
        assert_eq!(w.resolver.spec_kind(&w.market_id), SpecKind::WeightedKeys);
    }

    #[test]
    fn spec_kind_for_scaled_and_twap_paths() {
        let (f, cfg) = scaled_fixture_at(2_000, |env, reflector, _a, _b| ScaledPriceConfig {
            reflector: reflector.clone(),
            asset: OracleAsset::Other(Symbol::new(env, "XLM")),
            threshold: 2_000,
            threshold_decimals: 7,
            direction: PriceDirection::Above,
            max_staleness: 10,
        });
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::None);
        f.resolver.register_scaled_price_spec(&f.market_id, &cfg);
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::ScaledPrice);

        let (f, cfg) = twap_fixture(|env, reflector, _a, _b| {
            twap_price_spec(env, reflector, 2_000, PriceDirection::Above, 30, 2, 10)
        });
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::None);
        f.resolver.register_twap_spec(&f.market_id, &cfg);
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::Twap);
    }

    #[test]
    fn spec_kind_for_hybrid_and_committee_paths() {
        // Hybrid, revealed through the V2 envelope. The kind survives the
        // fallback opening (the Hybrid entry is never removed).
        let salt = [5u8; 32];
        let f = v2_fixture(salt, |env, r, a, b| {
            ResolutionSpec::Hybrid(HybridConfig {
                price: price_spec(env, r),
                fallback: signer_spec(env, a, b),
                fallback_after: 100,
            })
        });
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::None);
        f.resolver
            .register_spec_v2(&f.market_id, &envelope(&f, salt));
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::Hybrid);
        assert_eq!(
            f.resolver.state(&f.market_id),
            ResolutionState::HybridPricePending
        );
        assert_eq!(
            f.resolver.trade_status(&f.market_id).state,
            ResolutionState::HybridPricePending
        );

        // Committee: the market commits to a reusable committee registry entry.
        let salt = [6u8; 32];
        let f = v2_fixture(salt, |_env, _r, _a, _b| {
            ResolutionSpec::Committee(CommitteeRef {
                committee_id: 0,
                min_epoch: 0,
                max_rotation_delta: 1,
                dispute_window: 100,
            })
        });
        let members: Vec<Address> = Vec::from_array(
            &f.env,
            [
                Address::generate(&f.env),
                Address::generate(&f.env),
                Address::generate(&f.env),
            ],
        );
        let id = f
            .resolver
            .create_committee(&f.admin, &members, &2, &MIN_ROTATION_DELAY);
        assert_eq!(id, 0, "the fixture committed to the first committee id");
        f.resolver
            .register_spec_v2(&f.market_id, &envelope(&f, salt));
        assert_eq!(f.resolver.spec_kind(&f.market_id), SpecKind::Committee);
    }

    #[test]
    fn trade_status_reports_open_proposal_and_dispute() {
        let d = dispute_fixture(false);
        // dispute_fixture leaves a pending proposal (signers attested at 2_000).
        let t = d.f.resolver.trade_status(&d.f.market_id);
        assert_eq!(t.spec, SpecKind::Disputable);
        assert_eq!(t.state, ResolutionState::SignersPending);
        assert!(t.open_proposal);
        // A dispute moves the state to Disputed; the proposal stays pending.
        open(&d);
        let t = d.f.resolver.trade_status(&d.f.market_id);
        assert_eq!(t.state, ResolutionState::Disputed);
        assert!(t.open_proposal);
        // After the ruling the market is final.
        d.f.resolver.settle_dispute(&d.f.market_id, &Verdict::Yes);
        let t = d.f.resolver.trade_status(&d.f.market_id);
        assert_eq!(t.state, ResolutionState::Finalized);
    }

    // ── #297: committee epoch binding tests ──────────────────────────────────

    /// Helper: builds a committee market fixture with given members and
    /// threshold, advances time to close, and returns the fixture plus members.
    fn committee_market(
        member_count: u32,
        threshold: u32,
        max_rotation_delta: u32,
    ) -> (Fixture, std::vec::Vec<Address>) {
        let members_cell = std::cell::RefCell::new(std::vec::Vec::new());
        let f = fixture(|env, _r, _a, _b| {
            let list: std::vec::Vec<Address> =
                (0..member_count).map(|_| Address::generate(env)).collect();
            members_cell.borrow_mut().extend(list.iter().cloned());
            ResolutionSpec::Committee(CommitteeRef {
                committee_id: 0,
                min_epoch: 1,
                max_rotation_delta,
                dispute_window: 100,
            })
        });
        let members: std::vec::Vec<Address> = members_cell.into_inner();
        let member_vec = Vec::from_slice(&f.env, &members);
        f.resolver
            .create_committee(&f.admin, &member_vec, &threshold, &MIN_ROTATION_DELAY);
        f.resolver
            .register_committee_spec(&f.market_id, &CommitteeRef {
                committee_id: 0,
                min_epoch: 1,
                max_rotation_delta,
                dispute_window: 100,
            });
        (f, members)
    }

    #[test]
    fn rotation_after_attestations_does_not_drop_quorum() {
        let (f, members) = committee_market(3, 2, 1);
        f.env.ledger().set_timestamp(2_000);
        f.resolver
            .attest(&f.market_id, &members[0].clone(), &AttestedOutcome::Yes);
        f.resolver
            .attest(&f.market_id, &members[1].clone(), &AttestedOutcome::Yes);

        let pin = f.resolver.market_committee_epoch(&f.market_id);
        assert!(pin.is_some());
        assert_eq!(pin.unwrap().1, 1u32);

        let new_members = Vec::from_array(&f.env, [members[1].clone(), members[2].clone()]);
        f.resolver
            .propose_rotation(&0, &new_members, &2);
        f.env.ledger().set_timestamp(2_000 + MIN_ROTATION_DELAY + 1);
        f.resolver.execute_rotation(&0);

        // finalize_signers should still succeed — old members' votes count.
        f.env.ledger().set_timestamp(2_000 + 200);
        f.resolver.finalize_signers(&f.market_id);
    }

    #[test]
    fn rotation_after_close_new_members_cannot_attest() {
        let (f, members) = committee_market(3, 2, 1);
        f.env.ledger().set_timestamp(2_000);

        let new_member = Address::generate(&f.env);
        let new_members = Vec::from_array(&f.env, [new_member.clone(), members[2].clone()]);
        f.resolver
            .propose_rotation(&0, &new_members, &2);
        f.env.ledger().set_timestamp(2_000 + MIN_ROTATION_DELAY + 1);
        f.resolver.execute_rotation(&0);

        f.env.ledger().set_timestamp(2_000);
        f.resolver.pin_committee_epoch(&f.market_id);
        let pin = f.resolver.market_committee_epoch(&f.market_id).unwrap();
        assert_eq!(pin.1, 1u32, "should pin to epoch 1 (in force at close)");

        f.env.ledger().set_timestamp(2_000 + 10);
        let result = f
            .resolver
            .try_attest(&f.market_id, &new_member, &AttestedOutcome::Yes);
        assert_eq!(result, Err(Ok(Error::NotSigner)));
    }

    #[test]
    fn pin_committee_epoch_is_idempotent() {
        let (f, _members) = committee_market(3, 2, 1);
        f.env.ledger().set_timestamp(2_000);
        let first = f.resolver.pin_committee_epoch(&f.market_id);
        let second = f.resolver.pin_committee_epoch(&f.market_id);
        assert_eq!(first.1, second.1);
    }

    #[test]
    fn pin_committee_epoch_rejects_before_close() {
        let (f, _members) = committee_market(3, 2, 1);
        f.env.ledger().set_timestamp(1_000);
        let result = f.resolver.try_pin_committee_epoch(&f.market_id);
        assert_eq!(result, Err(Ok(Error::MarketNotClosed)));
    }

    #[test]
    fn committee_members_at_returns_snapshot() {
        let (f, _members) = committee_market(3, 2, 1);
        let (returned_members, threshold) = f.resolver.committee_members_at(&0, &1);
        assert_eq!(threshold, 2);
        assert_eq!(returned_members.len(), 3);
    }

    #[test]
    fn v2_committee_reveal_validates_committee_exists() {
        let salt = [9u8; 32];
        let f = v2_fixture(salt, |_env, _r, _a, _b| {
            ResolutionSpec::Committee(CommitteeRef {
                committee_id: 99,
                min_epoch: 1,
                max_rotation_delta: 1,
                dispute_window: 100,
            })
        });
        let result = f
            .resolver
            .try_register_spec_v2(&f.market_id, &envelope(&f, salt));
        assert_eq!(result, Err(Ok(Error::CommitteeNotFound)));
    }

    #[test]
    fn v2_committee_reveal_validates_max_rotation_delta_bound() {
        let salt = [10u8; 32];
        let f = v2_fixture(salt, |_env, _r, _a, _b| {
            ResolutionSpec::Committee(CommitteeRef {
                committee_id: 0,
                min_epoch: 1,
                max_rotation_delta: 99,
                dispute_window: 100,
            })
        });
        let members: Vec<Address> = Vec::from_array(
            &f.env,
            [
                Address::generate(&f.env),
                Address::generate(&f.env),
                Address::generate(&f.env),
            ],
        );
        f.resolver
            .create_committee(&f.admin, &members, &2, &MIN_ROTATION_DELAY);
        let result = f
            .resolver
            .try_register_spec_v2(&f.market_id, &envelope(&f, salt));
        assert_eq!(result, Err(Ok(Error::InvalidConfig)));
    }

    #[test]
    fn legacy_committee_without_epoch_start_pins_epoch_1() {
        let (f, _members) = committee_market(3, 2, 1);
        f.env.storage()
            .persistent()
            .remove(&DataKey::EpochStart(0, 1));
        f.env.ledger().set_timestamp(2_000);
        let pinned = f.resolver.pin_committee_epoch(&f.market_id);
        assert_eq!(pinned.1, 1u32);
    }

    // -----------------------------------------------------------------------
    // Issue #133: deployable SEP-40 test-oracle integration tests
    // -----------------------------------------------------------------------

    #[test]
    fn oracle_asset_xdr_matches_test_oracle_asset() {
        let env = Env::default();
        let sym = Symbol::new(&env, "XLM");
        let addr = Address::generate(&env);

        assert_eq!(
            OracleAsset::Other(sym.clone()).to_xdr(&env),
            ::test_oracle::Asset::Other(sym).to_xdr(&env),
        );
        assert_eq!(
            OracleAsset::Stellar(addr.clone()).to_xdr(&env),
            ::test_oracle::Asset::Stellar(addr).to_xdr(&env),
        );
    }

    #[test]
    fn price_mode_resolves_with_sep40_test_oracle() {
        // Off-boundary close_time (2_150) with resolution = 300 => slot = 2_100,
        // staleness delta = 50 <= max_staleness (300).
        let f = fixture_at(2_150, |env, _, _, _| {
            let oracle_admin = Address::generate(env);
            let base = ::test_oracle::Asset::Other(Symbol::new(env, "USD"));
            let oracle_id = env.register(
                ::test_oracle::TestOracle,
                (oracle_admin, base, 14u32, 300u32, 86_400u64),
            );
            let oracle = ::test_oracle::TestOracleClient::new(env, &oracle_id);
            oracle.add_asset(&::test_oracle::Asset::Other(Symbol::new(env, "XLM")));
            ResolutionSpec::Price(PriceConfig {
                reflector: oracle_id,
                asset: OracleAsset::Other(Symbol::new(env, "XLM")),
                threshold: 2_000,
                direction: PriceDirection::Above,
                max_staleness: 300,
            })
        });
        let ResolutionSpec::Price(cfg) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &cfg);

        // Advance past close_time so both test-oracle's FutureTimestamp check
        // and resolver's MarketNotClosed check pass.
        f.env.ledger().set_timestamp(2_200);
        let oracle = ::test_oracle::TestOracleClient::new(&f.env, &cfg.reflector);
        oracle.set_price(
            &::test_oracle::Asset::Other(Symbol::new(&f.env, "XLM")),
            &2_500,
            &2_100,
        );

        let outcome = f.resolver.resolve_price(&f.market_id);
        assert_eq!(outcome, Outcome::Yes);
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            market_core::MarketStatus::Resolved(market_core::Outcome::Yes),
        );
    }

    #[test]
    fn price_mode_stale_when_staleness_below_resolution() {
        // Off-boundary close_time (2_250) with resolution = 300 => aligned slot
        // is 2_100 (delta = 150s), which exceeds max_staleness = 60s.
        let f = fixture_at(2_250, |env, _, _, _| {
            let oracle_admin = Address::generate(env);
            let base = ::test_oracle::Asset::Other(Symbol::new(env, "USD"));
            let oracle_id = env.register(
                ::test_oracle::TestOracle,
                (oracle_admin, base, 14u32, 300u32, 86_400u64),
            );
            let oracle = ::test_oracle::TestOracleClient::new(env, &oracle_id);
            oracle.add_asset(&::test_oracle::Asset::Other(Symbol::new(env, "XLM")));
            ResolutionSpec::Price(PriceConfig {
                reflector: oracle_id,
                asset: OracleAsset::Other(Symbol::new(env, "XLM")),
                threshold: 2_000,
                direction: PriceDirection::Above,
                max_staleness: 60,
            })
        });
        let ResolutionSpec::Price(cfg) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_price_spec(&f.market_id, &cfg);

        f.env.ledger().set_timestamp(2_300);
        let oracle = ::test_oracle::TestOracleClient::new(&f.env, &cfg.reflector);
        oracle.set_price(
            &::test_oracle::Asset::Other(Symbol::new(&f.env, "XLM")),
            &2_500,
            &2_100,
        );

        let err = f.resolver.try_resolve_price(&f.market_id).unwrap_err();
        assert_eq!(err.unwrap(), Error::StalePrice);
    }

    // -----------------------------------------------------------------------
    // Issue #137: Adversarial hostile SEP-40 oracle suite
    // -----------------------------------------------------------------------

    mod adversarial {
        use super::*;
        use adversarial_mocks::harness::{deploy_oracle, OracleKind};
        use adversarial_mocks::{BudgetBurnerOracleClient, ExtremeOracleClient};

        fn setup_oracle_fixture(kind: OracleKind) -> (Fixture, Address) {
            let f = fixture_at(2_100, |env, _, _, _| {
                let oracle_id = deploy_oracle(env, kind);
                ResolutionSpec::Price(PriceConfig {
                    reflector: oracle_id,
                    asset: OracleAsset::Other(Symbol::new(env, "XLM")),
                    threshold: 2_000,
                    direction: PriceDirection::Above,
                    max_staleness: 300,
                })
            });
            let ResolutionSpec::Price(cfg) = f.spec.clone() else {
                unreachable!()
            };
            f.resolver.register_price_spec(&f.market_id, &cfg);
            f.env.ledger().set_timestamp(2_200);
            let oracle_id = cfg.reflector.clone();
            (f, oracle_id)
        }

        #[test]
        fn adversarial_resolve_price_rejects_zero_and_negative_price() {
            for bad_price in [0_i128, -1_i128, i128::MIN] {
                let (f, oracle_id) = setup_oracle_fixture(OracleKind::Extreme);
                ExtremeOracleClient::new(&f.env, &oracle_id).set_price(&bad_price);
                let state_before = f.resolver.state(&f.market_id);
                let err = f.resolver.try_resolve_price(&f.market_id).unwrap_err();
                assert_eq!(err.unwrap(), Error::InvalidPrice);
                assert_eq!(f.resolver.state(&f.market_id), state_before);
                assert_eq!(state_before, ResolutionState::Unconfigured);
            }
        }

        #[test]
        fn adversarial_resolve_price_extreme_positive_price_tolerated() {
            let (f, oracle_id) = setup_oracle_fixture(OracleKind::Extreme);
            ExtremeOracleClient::new(&f.env, &oracle_id).set_price(&i128::MAX);
            let outcome = f.resolver.resolve_price(&f.market_id);
            assert_eq!(outcome, Outcome::Yes);
        }

        #[test]
        fn adversarial_future_dated_price_is_stale() {
            let (f, _) = setup_oracle_fixture(OracleKind::Future);
            let state_before = f.resolver.state(&f.market_id);
            let err = f.resolver.try_resolve_price(&f.market_id).unwrap_err();
            assert_eq!(err.unwrap(), Error::StalePrice);
            assert_eq!(f.resolver.state(&f.market_id), state_before);
        }

        #[test]
        fn adversarial_none_oracle_fails_safely() {
            let (f, _) = setup_oracle_fixture(OracleKind::None);
            let state_before = f.resolver.state(&f.market_id);
            let err = f.resolver.try_resolve_price(&f.market_id).unwrap_err();
            assert_eq!(err.unwrap(), Error::StalePrice);
            assert_eq!(f.resolver.state(&f.market_id), state_before);
        }

        #[test]
        fn adversarial_resolve_price_with_panic_oracle_keeps_state_unconfigured() {
            let (f, _) = setup_oracle_fixture(OracleKind::Panic);
            let state_before = f.resolver.state(&f.market_id);
            let err = f.resolver.try_resolve_price(&f.market_id).unwrap_err();
            assert_eq!(err.unwrap(), Error::PriceUnavailable);
            assert_eq!(f.resolver.state(&f.market_id), state_before);
            assert_eq!(state_before, ResolutionState::Unconfigured);
        }

        #[test]
        fn adversarial_budget_burner_oracle_reverts_cleanly() {
            let (f, oracle_id) = setup_oracle_fixture(OracleKind::BudgetBurner);
            BudgetBurnerOracleClient::new(&f.env, &oracle_id).set_iterations(&50_000);
            let state_before = f.resolver.state(&f.market_id);
            f.env.cost_estimate().budget().reset_default();
            assert!(f.resolver.try_resolve_price(&f.market_id).is_err());
            f.env.cost_estimate().budget().reset_unlimited();
            assert_eq!(f.resolver.state(&f.market_id), state_before);
        }

        #[test]
        fn adversarial_wrong_shape_oracle_fails_safely() {
            let (f, _) = setup_oracle_fixture(OracleKind::WrongShape);
            let state_before = f.resolver.state(&f.market_id);
            let err = f.resolver.try_resolve_price(&f.market_id).unwrap_err();
            assert_eq!(err.unwrap(), Error::PriceUnavailable);
            assert_eq!(f.resolver.state(&f.market_id), state_before);
        }

        #[test]
        fn adversarial_guardian_void_succeeds_after_oracle_failure() {
            for kind in [
                OracleKind::Extreme,
                OracleKind::Future,
                OracleKind::None,
                OracleKind::Panic,
                OracleKind::WrongShape,
            ] {
                let (f, oracle_id) = setup_oracle_fixture(kind);
                if kind == OracleKind::Extreme {
                    ExtremeOracleClient::new(&f.env, &oracle_id).set_price(&0);
                }
                assert!(f.resolver.try_resolve_price(&f.market_id).is_err());
                // Advance past close_time + ORACLE_GRACE_SECS so guardian escape hatch opens.
                f.env.ledger().set_timestamp(2_100 + ORACLE_GRACE_SECS + 1);
                f.resolver
                    .guardian_void_market(&f.market_id, &GuardianReason::OracleUnavailable);
                assert_eq!(
                    f.market_core.get_market(&f.market_id).status,
                    market_core::MarketStatus::Void,
                );
                assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Issue #326: weighted-key v2 attestations (Invalid outcome)
    // -----------------------------------------------------------------------

    fn message_v2_for(
        f: &Fixture,
        resolver: &Address,
        market_id: u64,
        round: u32,
        outcome: AttestedOutcome,
    ) -> Bytes {
        let hash = f.market_core.get_market(&market_id).resolution_hash;
        f.env.as_contract(resolver, || {
            Resolver::attestation_message_v2(&f.env, market_id, round, &outcome, &hash)
        })
    }

    fn sign_v2(
        f: &Fixture,
        seed: u8,
        round: u32,
        outcome: AttestedOutcome,
    ) -> (BytesN<32>, BytesN<64>) {
        sign_message(
            f,
            seed,
            &message_v2_for(f, &f.resolver_id, f.market_id, round, outcome),
        )
    }

    fn proposal_of(f: &Fixture) -> Option<SignerProposalV2> {
        f.env.as_contract(&f.resolver_id, || {
            Resolver::load_proposal(&f.env, f.market_id)
        })
    }

    /// Nine keys of weight 1, threshold 3, so two outcomes can each reach it.
    fn wide_weighted_fixture() -> Fixture {
        let f = fixture(|env, _r, _a, _b| {
            ResolutionSpec::WeightedKeys(weighted_config(
                env,
                &[
                    (1, 1),
                    (2, 1),
                    (3, 1),
                    (4, 1),
                    (5, 1),
                    (6, 1),
                    (7, 1),
                    (8, 1),
                    (9, 1),
                ],
                3,
            ))
        });
        let ResolutionSpec::WeightedKeys(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_weighted_key_spec(&f.market_id, &spec);
        f.env.ledger().set_timestamp(2_000);
        f
    }

    #[test]
    fn weighted_v2_invalid_reaches_threshold_and_voids() {
        let f = weighted_fixture();
        let batch = sigs(
            &f,
            &[
                sign_v2(&f, 1, 0, AttestedOutcome::Invalid),
                sign_v2(&f, 2, 0, AttestedOutcome::Invalid),
            ],
        );
        f.resolver
            .submit_signatures_v2(&f.market_id, &AttestedOutcome::Invalid, &0, &batch);
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Invalid),
            3
        );
        assert_eq!(proposal_of(&f).unwrap().outcome, AttestedOutcome::Invalid);
        f.env.ledger().set_timestamp(2_000 + 100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Invalid
        );
        assert_eq!(
            f.market_core.get_market(&f.market_id).status,
            market_core::MarketStatus::Void
        );
    }

    #[test]
    fn weighted_v2_invalid_displaces_yes_once() {
        let f = wide_weighted_fixture();
        let yes = sigs(
            &f,
            &[
                sign(&f, 1, 0, &Outcome::Yes),
                sign(&f, 2, 0, &Outcome::Yes),
                sign(&f, 3, 0, &Outcome::Yes),
            ],
        );
        f.resolver
            .submit_signatures(&f.market_id, &Outcome::Yes, &0, &yes);
        assert_eq!(proposal_of(&f).unwrap().outcome, AttestedOutcome::Yes);

        let invalid = sigs(
            &f,
            &[
                sign_v2(&f, 4, 0, AttestedOutcome::Invalid),
                sign_v2(&f, 5, 0, AttestedOutcome::Invalid),
                sign_v2(&f, 6, 0, AttestedOutcome::Invalid),
            ],
        );
        f.resolver
            .submit_signatures_v2(&f.market_id, &AttestedOutcome::Invalid, &0, &invalid);
        assert_eq!(proposal_of(&f).unwrap().outcome, AttestedOutcome::Invalid);

        // A No quorum afterwards cannot move an Invalid proposal back.
        let no = sigs(
            &f,
            &[
                sign_v2(&f, 7, 0, AttestedOutcome::No),
                sign_v2(&f, 8, 0, AttestedOutcome::No),
                sign_v2(&f, 9, 0, AttestedOutcome::No),
            ],
        );
        f.resolver
            .submit_signatures_v2(&f.market_id, &AttestedOutcome::No, &0, &no);
        assert_eq!(proposal_of(&f).unwrap().outcome, AttestedOutcome::Invalid);
    }

    #[test]
    fn weighted_key_cannot_sign_two_outcomes_across_versions() {
        let f = weighted_fixture();
        // Key 1 signs Invalid in v2 ...
        f.resolver.submit_signatures_v2(
            &f.market_id,
            &AttestedOutcome::Invalid,
            &0,
            &sigs(&f, &[sign_v2(&f, 1, 0, AttestedOutcome::Invalid)]),
        );
        // ... so its v1 Yes and v2 No in the same round are skipped.
        f.resolver.submit_signatures(
            &f.market_id,
            &Outcome::Yes,
            &0,
            &sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes)]),
        );
        f.resolver.submit_signatures_v2(
            &f.market_id,
            &AttestedOutcome::No,
            &0,
            &sigs(&f, &[sign_v2(&f, 1, 0, AttestedOutcome::No)]),
        );
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Yes),
            0
        );
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::No),
            0
        );
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Invalid),
            2
        );

        // And the reverse: a v1 signer cannot sign again in v2.
        f.resolver.submit_signatures(
            &f.market_id,
            &Outcome::No,
            &0,
            &sigs(&f, &[sign(&f, 2, 0, &Outcome::No)]),
        );
        f.resolver.submit_signatures_v2(
            &f.market_id,
            &AttestedOutcome::Invalid,
            &0,
            &sigs(&f, &[sign_v2(&f, 2, 0, AttestedOutcome::Invalid)]),
        );
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Invalid),
            2
        );
    }

    #[test]
    fn weighted_mixed_v1_v2_yes_weights_sum() {
        let f = weighted_fixture();
        f.resolver.submit_signatures(
            &f.market_id,
            &Outcome::Yes,
            &0,
            &sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes)]),
        );
        assert!(proposal_of(&f).is_none());
        f.resolver.submit_signatures_v2(
            &f.market_id,
            &AttestedOutcome::Yes,
            &0,
            &sigs(&f, &[sign_v2(&f, 2, 0, AttestedOutcome::Yes)]),
        );
        // 2 (v1) + 1 (v2) reaches the threshold of 3, counted once each.
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Yes),
            3
        );
        assert_eq!(proposal_of(&f).unwrap().outcome, AttestedOutcome::Yes);
        let (legacy, v2): (u32, u32) = f.env.as_contract(&f.resolver_id, || {
            let s = f.env.storage().persistent();
            (
                s.get(&DataKey::Weight(f.market_id, 0, Outcome::Yes))
                    .unwrap(),
                s.get(&DataKey::WeightV2(f.market_id, 0, AttestedOutcome::Yes))
                    .unwrap(),
            )
        });
        assert_eq!((legacy, v2), (2, 1));
        f.env.ledger().set_timestamp(2_000 + 100);
        assert_eq!(
            f.resolver.finalize_signers(&f.market_id),
            AttestedOutcome::Yes
        );
    }

    #[test]
    #[should_panic]
    fn weighted_v2_signature_rejected_in_next_round() {
        let f = weighted_fixture();
        // Signed for round 0, submitted as round 1 after a cancel bumps it.
        let stale = sign_v2(&f, 1, 0, AttestedOutcome::Invalid);
        f.env.as_contract(&f.resolver_id, || {
            Resolver::persist(&f.env, &DataKey::Round(f.market_id), &1u32);
        });
        f.resolver.submit_signatures_v2(
            &f.market_id,
            &AttestedOutcome::Invalid,
            &1,
            &sigs(&f, &[stale]),
        );
    }

    #[test]
    fn weighted_v2_signature_rejected_on_other_resolver_or_market() {
        let f = weighted_fixture();
        let other = f.env.register(
            Resolver,
            ResolverArgs::__constructor(&f.admin, &f.market_core.address, &f.admin),
        );
        let foreign = sign_message(
            &f,
            1,
            &message_v2_for(&f, &other, f.market_id, 0, AttestedOutcome::Invalid),
        );
        let hash = f.market_core.get_market(&f.market_id).resolution_hash;
        let wrong_market_msg = f.env.as_contract(&f.resolver_id, || {
            Resolver::attestation_message_v2(
                &f.env,
                f.market_id + 1,
                0,
                &AttestedOutcome::Invalid,
                &hash,
            )
        });
        let wrong_market = sign_message(&f, 1, &wrong_market_msg);
        let v1_as_v2 = sign(&f, 1, 0, &Outcome::Yes);
        for sig in [foreign, wrong_market, v1_as_v2] {
            assert!(f
                .resolver
                .try_submit_signatures_v2(
                    &f.market_id,
                    &AttestedOutcome::Invalid,
                    &0,
                    &sigs(&f, &[sig]),
                )
                .is_err());
        }
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Invalid),
            0
        );
    }

    #[test]
    fn v1_disabled_flag_rejects_v1_submissions() {
        let f = weighted_fixture();
        assert!(!f.resolver.attest_v1_disabled());
        f.resolver.disable_attest_v1();
        assert!(f.resolver.attest_v1_disabled());
        assert_eq!(
            f.resolver.try_submit_signatures(
                &f.market_id,
                &Outcome::Yes,
                &0,
                &sigs(&f, &[sign(&f, 1, 0, &Outcome::Yes)]),
            ),
            Err(Ok(Error::WrongMode))
        );
        f.resolver.submit_signatures_v2(
            &f.market_id,
            &AttestedOutcome::Yes,
            &0,
            &sigs(&f, &[sign_v2(&f, 1, 0, AttestedOutcome::Yes)]),
        );
        assert_eq!(
            f.resolver
                .signature_weight(&f.market_id, &0, &AttestedOutcome::Yes),
            2
        );
    }

    #[test]
    fn resolution_role_covers_signers_weighted_and_guardian() {
        let f = weighted_fixture();
        let none = Vec::new(&f.env);
        let keys = Vec::from_array(
            &f.env,
            [
                BytesN::from_array(&f.env, &[0xee; 32]),
                weighted_key(&f.env, 1, 2).pubkey,
            ],
        );
        let who = Address::generate(&f.env);
        assert_eq!(
            f.resolver.resolution_role(&f.market_id, &who, &keys),
            ResolutionRole::WeightedKey(2)
        );
        assert_eq!(
            f.resolver.resolution_role(&f.market_id, &who, &none),
            ResolutionRole::None
        );
        assert_eq!(
            f.resolver.resolution_role(&f.market_id, &f.admin, &none),
            ResolutionRole::Guardian
        );

        let f = fixture(|env, _r, a, b| ResolutionSpec::Signers(signer_spec(env, a, b)));
        let ResolutionSpec::Signers(spec) = f.spec.clone() else {
            unreachable!()
        };
        f.resolver.register_signer_spec(&f.market_id, &spec);
        let none = Vec::new(&f.env);
        assert_eq!(
            f.resolver.resolution_role(&f.market_id, &f.signer_a, &none),
            ResolutionRole::Signer
        );
        assert_eq!(
            f.resolver
                .resolution_role(&f.market_id, &Address::generate(&f.env), &none),
            ResolutionRole::None
        );
    }

    // -----------------------------------------------------------------------
    // Issue #321: scaled snapshots and the TWAP sample store
    // -----------------------------------------------------------------------

    fn pd(price: i128, timestamp: u64) -> PriceData {
        PriceData { price, timestamp }
    }

    fn xlm(env: &Env) -> OracleAsset {
        OracleAsset::Other(Symbol::new(env, "XLM"))
    }

    fn scaled_cfg(env: &Env, reflector: &Address) -> ScaledPriceConfig {
        ScaledPriceConfig {
            reflector: reflector.clone(),
            asset: xlm(env),
            threshold: 2_000,
            threshold_decimals: 0,
            direction: PriceDirection::Above,
            max_staleness: 10,
        }
    }

    #[test]
    fn scaled_snapshot_survives_history_retention() {
        let (f, cfg) = scaled_fixture_at(2_000, |env, r, _a, _b| scaled_cfg(env, r));
        let feed = Sep40MockClient::new(&f.env, &f.reflector_id);
        feed.set_config(&0, &1);
        feed.set_history(&xlm(&f.env), &Vec::from_array(&f.env, [pd(2_500, 2_000)]));
        f.resolver.register_scaled_price_spec(&f.market_id, &cfg);
        f.env.ledger().set_timestamp(2_000);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver.snapshot_price(&f.market_id, &caller),
            pd(2_500, 2_000)
        );
        assert_eq!(
            f.resolver.try_snapshot_price(&f.market_id, &caller),
            Err(Ok(Error::SnapshotExists))
        );
        // The feed forgets the record; resolution still works from the pin.
        feed.set_history(&xlm(&f.env), &Vec::new(&f.env));
        f.env.ledger().set_timestamp(3_000);
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
    }

    #[test]
    fn scaled_snapshot_pins_decimals_against_later_change() {
        let (f, cfg) = scaled_fixture_at(2_000, |env, r, _a, _b| scaled_cfg(env, r));
        let feed = Sep40MockClient::new(&f.env, &f.reflector_id);
        // 2_500 at 0 decimals is above 2_000 ...
        feed.set_config(&0, &1);
        feed.set_history(&xlm(&f.env), &Vec::from_array(&f.env, [pd(2_500, 2_000)]));
        f.resolver.register_scaled_price_spec(&f.market_id, &cfg);
        f.env.ledger().set_timestamp(2_000);
        let snap_by = Address::generate(&f.env);
        f.resolver.snapshot_price(&f.market_id, &snap_by);
        assert_eq!(
            f.resolver
                .scaled_snapshot(&f.market_id)
                .unwrap()
                .feed_decimals,
            0
        );
        // ... and would be 0.25 (below) if the live feed now said 4 decimals.
        feed.set_config(&4, &1);
        assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
    }

    /// Grid of 10 s, window 100 s ending at close 2_000: slots 2_000 down to
    /// 1_910 (10 slots).
    fn twap_setup(history: &[(i128, u64)]) -> (Fixture, TwapConfig) {
        let (f, cfg) = twap_fixture(|env, reflector, _a, _b| {
            twap_price_spec(env, reflector, 2_000, PriceDirection::Above, 100, 2, 40)
        });
        let feed = Sep40MockClient::new(&f.env, &f.reflector_id);
        feed.set_config(&14, &10);
        let mut h = Vec::new(&f.env);
        for (p, t) in history {
            h.push_back(pd(*p, *t));
        }
        feed.set_history(&xlm(&f.env), &h);
        f.resolver.register_twap_spec(&f.market_id, &cfg);
        (f, cfg)
    }

    fn twap_history() -> std::vec::Vec<(i128, u64)> {
        // Gaps at 1_930 and 1_960, a varying price.
        [
            (1_900, 1_910),
            (2_100, 1_920),
            (2_050, 1_940),
            (1_980, 1_950),
            (2_400, 1_970),
            (2_200, 1_980),
            (2_150, 1_990),
            (1_990, 2_000),
        ]
        .to_vec()
    }

    #[test]
    fn twap_grid_pinned_against_resolution_change() {
        let (f, _cfg) = twap_setup(&twap_history());
        assert_eq!(f.resolver.twap_grid(&f.market_id), Some(10));
        f.env.ledger().set_timestamp(2_000);
        let expected = f.resolver.try_resolve_twap(&f.market_id);
        // A different live grid must not change which slots are read.
        let (g, _cfg) = twap_setup(&twap_history());
        Sep40MockClient::new(&g.env, &g.reflector_id).set_config(&14, &7);
        g.env.ledger().set_timestamp(2_000);
        assert_eq!(g.resolver.try_resolve_twap(&g.market_id), expected);
    }

    #[test]
    fn twap_partial_snapshot_equals_full_read() {
        // Reference: full live read.
        let (f, _cfg) = twap_setup(&twap_history());
        f.env.ledger().set_timestamp(2_000);
        let expected = f.resolver.resolve_twap(&f.market_id);
        // Every split point: store the oldest k slots, read the rest live.
        for k in 0..=10u32 {
            let (g, _cfg) = twap_setup(&twap_history());
            g.env.ledger().set_timestamp(2_000 + 10);
            let caller = Address::generate(&g.env);
            let mut stored = 0;
            while stored < k {
                let n =
                    g.resolver
                        .snapshot_twap_samples(&g.market_id, &caller, &(k - stored).min(8));
                assert!(n > 0);
                stored += n;
            }
            assert_eq!(g.resolver.twap_samples(&g.market_id).len(), k);
            assert_eq!(g.resolver.resolve_twap(&g.market_id), expected, "split {k}");
        }
    }

    #[test]
    fn twap_full_snapshot_resolves_with_empty_history() {
        let (f, _cfg) = twap_setup(&twap_history());
        f.env.ledger().set_timestamp(2_000);
        let expected = f.resolver.try_resolve_twap(&f.market_id);
        let (g, _cfg) = twap_setup(&twap_history());
        g.env.ledger().set_timestamp(2_000 + 10);
        let caller = Address::generate(&g.env);
        assert_eq!(
            g.resolver
                .snapshot_twap_samples(&g.market_id, &caller, &100),
            8
        );
        assert_eq!(
            g.resolver
                .snapshot_twap_samples(&g.market_id, &caller, &100),
            2
        );
        assert_eq!(
            g.resolver
                .snapshot_twap_samples(&g.market_id, &caller, &100),
            0
        );
        // The feed forgets everything (and would now fail on any read).
        Sep40MockClient::new(&g.env, &g.reflector_id).set_panic(&true);
        g.env.ledger().set_timestamp(10_000);
        assert_eq!(g.resolver.try_resolve_twap(&g.market_id), expected);
    }

    #[test]
    fn twap_presnapshot_before_close_for_past_slots() {
        let (f, _cfg) = twap_setup(&twap_history());
        // Before close: only slots <= now - res may store `Missing`, and
        // only slots <= now are read at all.
        f.env.ledger().set_timestamp(1_955);
        let caller = Address::generate(&f.env);
        let n = f.resolver.snapshot_twap_samples(&f.market_id, &caller, &8);
        // 1_910..=1_950: five slots, all already in the past.
        assert_eq!(n, 5);
        let stored = f.resolver.twap_samples(&f.market_id);
        assert_eq!(stored.get(1_930), Some(TwapSlot::Missing));
        assert_eq!(stored.get(1_950), Some(TwapSlot::Record(pd(1_980, 1_950))));
        assert!(stored.get(1_960).is_none());
    }

    #[test]
    fn twap_missing_not_stored_for_recent_slot() {
        let (f, _cfg) = twap_setup(&twap_history());
        // 1_960 has no record and is less than one grid period old.
        f.env.ledger().set_timestamp(1_965);
        let caller = Address::generate(&f.env);
        f.resolver.snapshot_twap_samples(&f.market_id, &caller, &8);
        assert!(f.resolver.twap_samples(&f.market_id).get(1_960).is_none());
        f.env.ledger().set_timestamp(1_970);
        f.resolver.snapshot_twap_samples(&f.market_id, &caller, &8);
        assert_eq!(
            f.resolver.twap_samples(&f.market_id).get(1_960),
            Some(TwapSlot::Missing)
        );
    }

    #[test]
    fn twap_snapshot_rejects_invalid_record() {
        // A non-positive price in the window is rejected exactly like the
        // resolution path rejects it, and nothing from that call is stored.
        let (f, _cfg) = twap_setup(&[(2_000, 1_910), (0, 1_920), (2_000, 1_930)]);
        f.env.ledger().set_timestamp(2_010);
        let caller = Address::generate(&f.env);
        assert_eq!(
            f.resolver
                .try_snapshot_twap_samples(&f.market_id, &caller, &8),
            Err(Ok(Error::InvalidPrice))
        );
        assert_eq!(f.resolver.twap_samples(&f.market_id).len(), 0);
        assert_eq!(
            f.resolver.try_resolve_twap(&f.market_id),
            Err(Ok(Error::InvalidPrice))
        );
    }

    #[test]
    fn twap_from_slots_matches_mixed_sources_property() {
        // Pseudo-random histories with gaps and duplicate answers.
        let env = Env::default();
        let reflector = Address::generate(&env);
        let cfg = twap_price_spec(&env, &reflector, 2_000, PriceDirection::Above, 100, 2, 40);
        let mut seed: u64 = 0x9e37_79b9;
        for _case in 0..200 {
            let mut slots: Vec<(u64, TwapSlot)> = Vec::new(&env);
            let mut ts = 2_000u64;
            while ts > 1_900 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let r = (seed >> 33) % 10;
                let slot = match r {
                    0 | 1 => TwapSlot::Missing,
                    // Duplicate of an older record (nearest-earlier feeds).
                    2 => {
                        TwapSlot::Record(pd(1_000 + (seed % 2_000) as i128, ts.saturating_sub(10)))
                    }
                    _ => TwapSlot::Record(pd(1_000 + (seed % 2_000) as i128, ts)),
                };
                slots.push_back((ts, slot));
                ts -= 10;
            }
            let reference = Resolver::twap_from_slots(&env, &cfg, 2_000, &slots);
            // Folding the same ordered answers in pieces gives the same result.
            let start = 2_000u64 - cfg.window;
            let mut samples: Vec<(u64, i128)> = Vec::new(&env);
            let mut err = None;
            for (_, slot) in slots.iter() {
                if let Err(e) = Resolver::twap_fold_slot(&mut samples, 2_000, start, &slot) {
                    err = Some(e);
                    break;
                }
            }
            let folded = match err {
                Some(e) => Err(e),
                None => Resolver::twap_finish(&cfg, 2_000, start, &samples),
            };
            assert_eq!(reference, folded);
        }
    }

    #[test]
    fn guardian_options_no_oracle_unavailable_after_full_snapshot() {
        let (f, _cfg) = twap_setup(&twap_history());
        f.env.ledger().set_timestamp(2_010);
        let caller = Address::generate(&f.env);
        while f.resolver.snapshot_twap_samples(&f.market_id, &caller, &8) > 0 {}
        Sep40MockClient::new(&f.env, &f.reflector_id).set_panic(&true);
        f.env.ledger().set_timestamp(2_000 + ORACLE_GRACE_SECS + 1);
        let options = f.resolver.guardian_options(&f.market_id);
        assert!(!options.contains(&GuardianReason::OracleUnavailable));
    }

    // ---- guardian role, per-market snapshot and committee veto (#344) ------
    //
    // Every guarded call below runs under explicit `mock_auths` entries, so a
    // passing call proves exactly who authorised it. Setup that is not under
    // test (fixture construction, signer attestations) keeps the fixture's
    // `mock_all_auths`.
    mod guardian_role {
        use super::*;
        use soroban_sdk::Val;

        const DELAY: u64 = 3_600;

        /// Arms exactly one signer for the next call into the resolver.
        fn auth(f: &Fixture, who: &Address, fn_name: &str, args: Vec<Val>) {
            auth_all(f, core::slice::from_ref(who), fn_name, args);
        }

        /// Arms several signers (a committee) for the next call.
        fn auth_all(f: &Fixture, who: &[Address], fn_name: &str, args: Vec<Val>) {
            let invoke = MockAuthInvoke {
                contract: &f.resolver_id,
                fn_name,
                args,
                sub_invokes: &[],
            };
            let mocks: std::vec::Vec<MockAuth> = who
                .iter()
                .map(|address| MockAuth {
                    address,
                    invoke: &invoke,
                })
                .collect();
            f.env.mock_auths(&mocks);
        }

        fn emitted<E: soroban_sdk::Event>(f: &Fixture, event: &E) -> bool {
            let want = soroban_sdk::Event::to_xdr(event, &f.env, &f.resolver_id);
            f.env
                .events()
                .all()
                .filter_by_contract(&f.resolver_id)
                .events()
                .contains(&want)
        }

        fn sets_minted(f: &Fixture) -> i128 {
            f.market_core.get_market(&f.market_id).sets_minted
        }

        fn new_members(f: &Fixture, n: usize) -> std::vec::Vec<Address> {
            (0..n).map(|_| Address::generate(&f.env)).collect()
        }

        /// A committee in the resolver's registry, created by `owner`.
        fn committee(f: &Fixture, owner: &Address, members: &[Address], k: u32) -> u64 {
            let list = Vec::from_slice(&f.env, members);
            auth(
                f,
                owner,
                "create_committee",
                (owner.clone(), list.clone(), k, MIN_ROTATION_DELAY).into_val(&f.env),
            );
            f.resolver
                .create_committee(owner, &list, &k, &MIN_ROTATION_DELAY)
        }

        fn set_veto(f: &Fixture, cfg: Option<VetoConfig>) {
            auth(
                f,
                &f.admin,
                "set_veto_config",
                (cfg.clone(),).into_val(&f.env),
            );
            f.resolver.set_veto_config(&cfg);
        }

        /// Hands the guardian role to `new` through the two-step flow.
        fn transfer_guardian(f: &Fixture, new: &Address) {
            let target = GuardianRef::Address(new.clone());
            auth(
                f,
                &f.admin,
                "propose_guardian",
                (target.clone(),).into_val(&f.env),
            );
            f.resolver.propose_guardian(&target);
            let none: Vec<Address> = Vec::new(&f.env);
            auth(f, new, "accept_guardian", (none.clone(),).into_val(&f.env));
            f.resolver.accept_guardian(&none);
        }

        fn void_args(f: &Fixture, reason: GuardianReason) -> Vec<Val> {
            (f.market_id, reason).into_val(&f.env)
        }

        /// The fixture's market left unrevealed past the reveal grace, so the
        /// guardian may void it with `UnrevealedSpec`.
        fn unrevealed_past_grace() -> Fixture {
            let f =
                fixture(|env, reflector, _a, _b| ResolutionSpec::Price(price_spec(env, reflector)));
            f.env.ledger().set_timestamp(2_000 + REVEAL_GRACE_SECS + 1);
            f.env.set_auths(&[]);
            f
        }

        /// A veto config whose threshold makes the fixture market large
        /// (`large`) or just below it.
        fn veto_cfg(f: &Fixture, committee_id: u64, large: bool) -> VetoConfig {
            let minted = sets_minted(f);
            assert!(minted > 0, "fixture market must have open interest");
            VetoConfig {
                committee_id,
                threshold_sets: if large { minted } else { minted + 1 },
                delay_secs: DELAY,
            }
        }

        #[test]
        fn admin_cannot_act_as_guardian_after_accept_guardian() {
            let f = unrevealed_past_grace();
            // Pre-#344 state: no `Guardian` entry, so the admin is the guardian.
            f.env.as_contract(&f.resolver_id, || {
                f.env.storage().instance().remove(&DataKey::Guardian);
            });
            assert_eq!(f.resolver.guardian(), GuardianRef::Address(f.admin.clone()));

            let guardian = Address::generate(&f.env);
            transfer_guardian(&f, &guardian);
            // `events().all()` holds the last invocation's events: check first.
            assert!(emitted(
                &f,
                &GuardianChanged {
                    old: GuardianRef::Address(f.admin.clone()),
                    new: GuardianRef::Address(guardian.clone()),
                }
            ));
            assert_eq!(
                f.resolver.guardian(),
                GuardianRef::Address(guardian.clone())
            );

            let args = void_args(&f, GuardianReason::UnrevealedSpec);
            auth(&f, &f.admin, "guardian_void_market", args.clone());
            assert!(f
                .resolver
                .try_guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec)
                .is_err());
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Open
            );

            auth(&f, &guardian, "guardian_void_market", args);
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Void
            );
        }

        #[test]
        fn guardian_two_step_transfer_with_expiry() {
            let f = unrevealed_past_grace();
            let new = Address::generate(&f.env);
            let target = GuardianRef::Address(new.clone());
            let none: Vec<Address> = Vec::new(&f.env);

            // Only the admin proposes.
            let outsider = Address::generate(&f.env);
            auth(
                &f,
                &outsider,
                "propose_guardian",
                (target.clone(),).into_val(&f.env),
            );
            assert!(f.resolver.try_propose_guardian(&target).is_err());
            assert_eq!(f.resolver.pending_guardian(), None);

            auth(
                &f,
                &f.admin,
                "propose_guardian",
                (target.clone(),).into_val(&f.env),
            );
            f.resolver.propose_guardian(&target);
            let proposed_at = f.env.ledger().timestamp();
            assert_eq!(
                f.resolver.pending_guardian(),
                Some(PendingGuardian {
                    guardian: target.clone(),
                    expires_at: proposed_at + ADMIN_PROPOSAL_TTL_SECS,
                })
            );
            // Proposing changes nothing yet.
            assert_eq!(f.resolver.guardian(), GuardianRef::Address(f.admin.clone()));

            // Only the proposed guardian accepts.
            auth(
                &f,
                &outsider,
                "accept_guardian",
                (none.clone(),).into_val(&f.env),
            );
            assert!(f.resolver.try_accept_guardian(&none).is_err());

            // Expired: rejected even with the right signer.
            f.env
                .ledger()
                .set_timestamp(proposed_at + ADMIN_PROPOSAL_TTL_SECS + 1);
            auth(
                &f,
                &new,
                "accept_guardian",
                (none.clone(),).into_val(&f.env),
            );
            assert_eq!(
                f.resolver.try_accept_guardian(&none),
                Err(Ok(Error::PendingGuardianExpired))
            );

            // Cancel: only the admin, and afterwards nothing is pending.
            auth(
                &f,
                &outsider,
                "cancel_guardian_transfer",
                ().into_val(&f.env),
            );
            assert!(f.resolver.try_cancel_guardian_transfer().is_err());
            auth(
                &f,
                &f.admin,
                "cancel_guardian_transfer",
                ().into_val(&f.env),
            );
            f.resolver.cancel_guardian_transfer();
            assert_eq!(f.resolver.pending_guardian(), None);
            auth(
                &f,
                &new,
                "accept_guardian",
                (none.clone(),).into_val(&f.env),
            );
            assert_eq!(
                f.resolver.try_accept_guardian(&none),
                Err(Ok(Error::NoPendingGuardian))
            );

            // A fresh proposal accepted at exactly `expires_at` succeeds.
            auth(
                &f,
                &f.admin,
                "propose_guardian",
                (target.clone(),).into_val(&f.env),
            );
            f.resolver.propose_guardian(&target);
            let expires_at = f.resolver.pending_guardian().unwrap().expires_at;
            f.env.ledger().set_timestamp(expires_at);
            auth(
                &f,
                &new,
                "accept_guardian",
                (none.clone(),).into_val(&f.env),
            );
            f.resolver.accept_guardian(&none);
            assert_eq!(f.resolver.guardian(), target);
            assert_eq!(f.resolver.pending_guardian(), None);
            // The admin role itself is untouched.
            assert_eq!(f.resolver.admin(), f.admin);
        }

        #[test]
        fn market_guardian_snapshotted_at_reveal() {
            let f = signer_fixture();
            f.env.ledger().set_timestamp(2_000);
            f.resolver
                .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes);
            f.resolver
                .attest(&f.market_id, &f.signer_b, &AttestedOutcome::Yes);
            f.env.set_auths(&[]);
            assert_eq!(
                f.resolver.market_guardian(&f.market_id),
                GuardianRef::Address(f.admin.clone())
            );

            let later = Address::generate(&f.env);
            transfer_guardian(&f, &later);
            // The revealed market keeps the guardian it was revealed under.
            assert_eq!(
                f.resolver.market_guardian(&f.market_id),
                GuardianRef::Address(f.admin.clone())
            );
            // A market that has not been revealed follows the new guardian.
            assert_eq!(
                f.resolver.market_guardian(&(f.market_id + 1)),
                GuardianRef::Address(later.clone())
            );

            let args = void_args(&f, GuardianReason::DisputeUpheld);
            auth(&f, &later, "cancel_proposal", args.clone());
            assert!(f
                .resolver
                .try_cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld)
                .is_err());
            auth(&f, &f.admin, "cancel_proposal", args);
            f.resolver
                .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);
            assert_eq!(f.resolver.cancel_count(&f.market_id), 1);
        }

        #[test]
        fn small_market_guardian_void_is_immediate() {
            let f = unrevealed_past_grace();
            let members = new_members(&f, 3);
            let id = committee(&f, &f.admin, &members, 2);
            let cfg = veto_cfg(&f, id, false);
            set_veto(&f, Some(cfg));
            assert_eq!(
                f.resolver.guardian_options_v2(&f.market_id),
                Vec::from_array(
                    &f.env,
                    [GuardianOption {
                        reason: GuardianReason::UnrevealedSpec,
                        delayed: false,
                    }]
                )
            );

            auth(
                &f,
                &f.admin,
                "guardian_void_market",
                void_args(&f, GuardianReason::UnrevealedSpec),
            );
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);
            assert!(emitted(
                &f,
                &GuardianAction {
                    market_id: f.market_id,
                    action: GuardianActionKind::Void,
                    reason: GuardianReason::UnrevealedSpec,
                    at: f.env.ledger().timestamp(),
                }
            ));
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Void
            );
            assert_eq!(f.resolver.pending_guardian_act(&f.market_id), None);
        }

        #[test]
        fn large_market_guardian_void_is_scheduled_and_executes_after_delay() {
            let f = unrevealed_past_grace();
            let members = new_members(&f, 3);
            let id = committee(&f, &f.admin, &members, 2);
            set_veto(&f, Some(veto_cfg(&f, id, true)));
            assert_eq!(
                f.resolver.guardian_options_v2(&f.market_id),
                Vec::from_array(
                    &f.env,
                    [GuardianOption {
                        reason: GuardianReason::UnrevealedSpec,
                        delayed: true,
                    }]
                )
            );

            let now = f.env.ledger().timestamp();
            let minted = sets_minted(&f);
            let args = void_args(&f, GuardianReason::UnrevealedSpec);
            auth(&f, &f.admin, "guardian_void_market", args.clone());
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);
            assert!(emitted(
                &f,
                &GuardianActScheduled {
                    market_id: f.market_id,
                    kind: GuardianActionKind::Void,
                    reason: Some(GuardianReason::UnrevealedSpec),
                    verdict: None,
                    eta: now + DELAY,
                    sets_minted: minted,
                }
            ));
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Open
            );
            let act = f.resolver.pending_guardian_act(&f.market_id).unwrap();
            assert_eq!(act.eta, now + DELAY);
            assert_eq!(
                act.detail,
                GuardianActDetail::Reason(GuardianReason::UnrevealedSpec)
            );
            assert_eq!(act.veto_committee_id, id);
            assert_eq!(act.vetoes, 0);

            // While pending: no second act, and no options are offered.
            assert!(f.resolver.guardian_options(&f.market_id).is_empty());
            auth(&f, &f.admin, "guardian_void_market", args);
            assert_eq!(
                f.resolver
                    .try_guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec),
                Err(Ok(Error::GuardianActPending))
            );

            // Lowering open interest below the threshold cannot make it
            // immediate either: the config change applies to new acts only.
            set_veto(&f, Some(veto_cfg(&f, id, false)));
            assert!(f.resolver.pending_guardian_act(&f.market_id).is_some());

            f.env.ledger().set_timestamp(now + DELAY - 1);
            assert_eq!(
                f.resolver.try_execute_guardian_act(&f.market_id),
                Err(Ok(Error::GuardianActNotReady))
            );

            // Permissionless at eta: no auth entries are armed.
            f.env.ledger().set_timestamp(now + DELAY);
            f.env.set_auths(&[]);
            assert!(f.resolver.execute_guardian_act(&f.market_id));
            assert!(emitted(
                &f,
                &GuardianAction {
                    market_id: f.market_id,
                    action: GuardianActionKind::Void,
                    reason: GuardianReason::UnrevealedSpec,
                    at: now + DELAY,
                }
            ));
            assert!(emitted(
                &f,
                &GuardianActExecuted {
                    market_id: f.market_id,
                    kind: GuardianActionKind::Void,
                    reason: Some(GuardianReason::UnrevealedSpec),
                    verdict: None,
                    sets_minted: minted,
                    at: now + DELAY,
                }
            ));
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Void
            );
            assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Finalized);
            assert_eq!(f.resolver.pending_guardian_act(&f.market_id), None);
            assert_eq!(
                f.resolver.try_execute_guardian_act(&f.market_id),
                Err(Ok(Error::NoGuardianAct))
            );
        }

        #[test]
        fn veto_committee_blocks_scheduled_void() {
            let f = unrevealed_past_grace();
            let members = new_members(&f, 3);
            let id = committee(&f, &f.admin, &members, 2);
            set_veto(&f, Some(veto_cfg(&f, id, true)));
            let args = void_args(&f, GuardianReason::UnrevealedSpec);
            auth(&f, &f.admin, "guardian_void_market", args.clone());
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);

            let veto = |who: &Address| {
                auth(
                    &f,
                    who,
                    "veto_guardian_act",
                    (f.market_id, who.clone()).into_val(&f.env),
                );
                f.resolver.try_veto_guardian_act(&f.market_id, who)
            };

            let outsider = Address::generate(&f.env);
            assert_eq!(veto(&outsider), Err(Ok(Error::NotSigner)));
            // A member cannot vote under another member's name.
            auth(
                &f,
                &members[0],
                "veto_guardian_act",
                (f.market_id, members[1].clone()).into_val(&f.env),
            );
            assert!(f
                .resolver
                .try_veto_guardian_act(&f.market_id, &members[1])
                .is_err());

            assert_eq!(veto(&members[0]), Ok(Ok(())));
            assert_eq!(veto(&members[0]), Err(Ok(Error::AlreadyAttested)));
            assert_eq!(
                f.resolver
                    .pending_guardian_act(&f.market_id)
                    .unwrap()
                    .vetoes,
                1
            );

            assert_eq!(veto(&members[1]), Ok(Ok(())));
            assert!(emitted(
                &f,
                &GuardianActVetoed {
                    market_id: f.market_id,
                    kind: GuardianActionKind::Void,
                    vetoes: 2,
                }
            ));
            assert_eq!(f.resolver.pending_guardian_act(&f.market_id), None);

            f.env
                .ledger()
                .set_timestamp(f.env.ledger().timestamp() + DELAY);
            assert_eq!(
                f.resolver.try_execute_guardian_act(&f.market_id),
                Err(Ok(Error::NoGuardianAct))
            );
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Open
            );

            // A new act starts from zero vetoes: earlier votes were cleared.
            auth(&f, &f.admin, "guardian_void_market", args);
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);
            assert_eq!(veto(&members[0]), Ok(Ok(())));
            assert_eq!(
                f.resolver
                    .pending_guardian_act(&f.market_id)
                    .unwrap()
                    .vetoes,
                1
            );
        }

        #[test]
        fn veto_committee_epoch_pinned_at_scheduling() {
            let f = unrevealed_past_grace();
            let members = new_members(&f, 2);
            let id = committee(&f, &f.admin, &members, 1);
            // A rotation to a disjoint member set, executable after a day.
            let rotated = new_members(&f, 1);
            let list = Vec::from_slice(&f.env, &rotated);
            auth(
                &f,
                &f.admin,
                "propose_rotation",
                (id, list.clone(), 1u32).into_val(&f.env),
            );
            f.resolver.propose_rotation(&id, &list, &1u32);

            set_veto(
                &f,
                Some(VetoConfig {
                    committee_id: id,
                    threshold_sets: sets_minted(&f),
                    delay_secs: MAX_GUARDIAN_DELAY,
                }),
            );
            auth(
                &f,
                &f.admin,
                "guardian_void_market",
                void_args(&f, GuardianReason::UnrevealedSpec),
            );
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec);
            assert_eq!(
                f.resolver
                    .pending_guardian_act(&f.market_id)
                    .unwrap()
                    .veto_epoch,
                1
            );

            f.env
                .ledger()
                .set_timestamp(f.env.ledger().timestamp() + MIN_ROTATION_DELAY);
            assert_eq!(f.resolver.execute_rotation(&id), 2);

            // The rotated-in member was not on the committee when the act was
            // scheduled; the rotated-out member still was.
            auth(
                &f,
                &rotated[0],
                "veto_guardian_act",
                (f.market_id, rotated[0].clone()).into_val(&f.env),
            );
            assert_eq!(
                f.resolver.try_veto_guardian_act(&f.market_id, &rotated[0]),
                Err(Ok(Error::NotSigner))
            );
            auth(
                &f,
                &members[0],
                "veto_guardian_act",
                (f.market_id, members[0].clone()).into_val(&f.env),
            );
            f.resolver.veto_guardian_act(&f.market_id, &members[0]);
            assert_eq!(f.resolver.pending_guardian_act(&f.market_id), None);
        }

        #[test]
        fn scheduled_cancel_freezes_finalize_until_resolved() {
            for vetoed in [false, true] {
                let f = signer_fixture();
                f.env.ledger().set_timestamp(2_000);
                f.resolver
                    .attest(&f.market_id, &f.signer_a, &AttestedOutcome::Yes);
                f.resolver
                    .attest(&f.market_id, &f.signer_b, &AttestedOutcome::Yes);
                f.env.set_auths(&[]);
                let members = new_members(&f, 1);
                let id = committee(&f, &f.admin, &members, 1);
                set_veto(&f, Some(veto_cfg(&f, id, true)));

                // Decided inside the dispute window (proposed at 2_000, window 100).
                f.env.ledger().set_timestamp(2_050);
                auth(
                    &f,
                    &f.admin,
                    "cancel_proposal",
                    void_args(&f, GuardianReason::DisputeUpheld),
                );
                f.resolver
                    .cancel_proposal(&f.market_id, &GuardianReason::DisputeUpheld);
                assert_eq!(f.resolver.cancel_count(&f.market_id), 0);
                assert!(f.resolver.pending_guardian_act(&f.market_id).is_some());

                // The window has closed, but the pending act freezes finalization.
                f.env.ledger().set_timestamp(2_100);
                assert_eq!(
                    f.resolver.try_finalize_signers(&f.market_id),
                    Err(Ok(Error::DisputeWindowOpen))
                );

                if vetoed {
                    auth(
                        &f,
                        &members[0],
                        "veto_guardian_act",
                        (f.market_id, members[0].clone()).into_val(&f.env),
                    );
                    f.resolver.veto_guardian_act(&f.market_id, &members[0]);
                    // The vetoed cancel never happened: the proposal finalizes.
                    assert_eq!(
                        f.resolver.finalize_signers(&f.market_id),
                        AttestedOutcome::Yes
                    );
                    assert_eq!(f.resolver.cancel_count(&f.market_id), 0);
                } else {
                    // Executed after the window because it was decided inside it.
                    f.env.ledger().set_timestamp(2_050 + DELAY);
                    assert!(f.resolver.execute_guardian_act(&f.market_id));
                    assert!(emitted(
                        &f,
                        &GuardianAction {
                            market_id: f.market_id,
                            action: GuardianActionKind::CancelProposal,
                            reason: GuardianReason::DisputeUpheld,
                            at: 2_050 + DELAY,
                        }
                    ));
                    assert_eq!(f.resolver.cancel_count(&f.market_id), 1);
                    assert_eq!(
                        f.resolver.try_finalize_signers(&f.market_id),
                        Err(Ok(Error::NoProposal))
                    );
                }
            }
        }

        #[test]
        fn execute_rechecks_reason_feed_recovered() {
            // A record before close_time only: the feed cannot settle the market.
            let f = price_fixture(2_500, 1_000);
            f.env.ledger().set_timestamp(2_000 + ORACLE_GRACE_SECS + 1);
            f.env.set_auths(&[]);
            assert!(f
                .resolver
                .guardian_options(&f.market_id)
                .contains(GuardianReason::OracleUnavailable));
            let members = new_members(&f, 1);
            let id = committee(&f, &f.admin, &members, 1);
            set_veto(&f, Some(veto_cfg(&f, id, true)));
            auth(
                &f,
                &f.admin,
                "guardian_void_market",
                void_args(&f, GuardianReason::OracleUnavailable),
            );
            f.resolver
                .guardian_void_market(&f.market_id, &GuardianReason::OracleUnavailable);

            // The feed recovers before the delay runs out.
            let ResolutionSpec::Price(spec) = f.spec.clone() else {
                unreachable!()
            };
            Sep40MockClient::new(&f.env, &f.reflector_id).set_history(
                &spec.asset,
                &Vec::from_array(
                    &f.env,
                    [PriceData {
                        price: 2_500,
                        timestamp: 2_000,
                    }],
                ),
            );
            let at = f.env.ledger().timestamp() + DELAY;
            f.env.ledger().set_timestamp(at);
            assert!(!f.resolver.execute_guardian_act(&f.market_id));
            assert!(emitted(
                &f,
                &GuardianActDropped {
                    market_id: f.market_id,
                    kind: GuardianActionKind::Void,
                    reason: Some(GuardianReason::OracleUnavailable),
                    at,
                }
            ));
            assert_eq!(f.resolver.pending_guardian_act(&f.market_id), None);
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Open
            );
            // The market resolves from the recovered feed.
            assert_eq!(f.resolver.resolve_price(&f.market_id), Outcome::Yes);
        }

        #[test]
        fn committee_guardian_requires_threshold_signers() {
            let f = unrevealed_past_grace();
            let members = new_members(&f, 3);
            let id = committee(&f, &f.admin, &members, 2);
            let target = GuardianRef::Committee(id);
            auth(
                &f,
                &f.admin,
                "propose_guardian",
                (target.clone(),).into_val(&f.env),
            );
            f.resolver.propose_guardian(&target);

            let accept = |signers: &[Address], signing: &[Address]| {
                let list = Vec::from_slice(&f.env, signers);
                auth_all(
                    &f,
                    signing,
                    "accept_guardian",
                    (list.clone(),).into_val(&f.env),
                );
                f.resolver.try_accept_guardian(&list)
            };
            let m = &members;
            assert_eq!(
                accept(&[m[0].clone()], &[m[0].clone()]),
                Err(Ok(Error::GuardianThresholdNotMet))
            );
            assert_eq!(
                accept(&[m[0].clone(), m[0].clone()], &[m[0].clone()]),
                Err(Ok(Error::DuplicateMember))
            );
            let outsider = Address::generate(&f.env);
            assert_eq!(
                accept(&[m[0].clone(), outsider.clone()], &[m[0].clone(), outsider]),
                Err(Ok(Error::NotSigner))
            );
            // Listed but not signing.
            assert!(accept(&[m[0].clone(), m[1].clone()], &[m[0].clone()]).is_err());
            assert_eq!(
                accept(&[m[0].clone(), m[1].clone()], &[m[0].clone(), m[1].clone()]),
                Ok(Ok(()))
            );
            assert_eq!(f.resolver.guardian(), target);

            // The pre-#344 entrypoint cannot carry a committee's signatures.
            auth(
                &f,
                &m[0],
                "guardian_void_market",
                void_args(&f, GuardianReason::UnrevealedSpec),
            );
            assert_eq!(
                f.resolver
                    .try_guardian_void_market(&f.market_id, &GuardianReason::UnrevealedSpec),
                Err(Ok(Error::GuardianSignersRequired))
            );

            let void = |signers: &[Address]| {
                let list = Vec::from_slice(&f.env, signers);
                auth_all(
                    &f,
                    signers,
                    "guardian_void_market_v2",
                    (f.market_id, GuardianReason::UnrevealedSpec, list.clone()).into_val(&f.env),
                );
                f.resolver.try_guardian_void_market_v2(
                    &f.market_id,
                    &GuardianReason::UnrevealedSpec,
                    &list,
                )
            };
            assert_eq!(
                void(&[m[2].clone()]),
                Err(Ok(Error::GuardianThresholdNotMet))
            );
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Open
            );
            assert_eq!(void(&[m[1].clone(), m[2].clone()]), Ok(Ok(())));
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Void
            );
        }

        #[test]
        fn settle_dispute_uses_guardian_not_admin() {
            let f = fixture(|env, _r, a, b| {
                ResolutionSpec::SignersDisputable(DisputableSignerConfig {
                    signers: Vec::from_array(env, [a.clone(), b.clone()]),
                    threshold: 2,
                    dispute_window: 100,
                    dispute_bond: BOND,
                    escalation: Escalation::Guardian,
                    escalation_timeout: 1_000,
                })
            });
            let ResolutionSpec::SignersDisputable(spec) = f.spec.clone() else {
                unreachable!()
            };
            // A distinct guardian is in place before the market is revealed.
            f.env.set_auths(&[]);
            let guardian = Address::generate(&f.env);
            transfer_guardian(&f, &guardian);
            f.env.mock_all_auths();
            f.resolver.register_disputable_spec(&f.market_id, &spec);
            f.env.ledger().set_timestamp(2_000);
            f.resolver
                .attest(&f.market_id, &f.signer_a, &AttestedOutcome::No);
            f.resolver
                .attest(&f.market_id, &f.signer_b, &AttestedOutcome::No);
            let disputer = Address::generate(&f.env);
            let collateral = f.market_core.get_config().collateral;
            StellarAssetClient::new(&f.env, &collateral).mint(&disputer, &(2 * BOND));
            f.resolver
                .dispute(&f.market_id, &disputer, &Some(Outcome::Yes));
            f.env.set_auths(&[]);
            assert_eq!(
                f.resolver.market_guardian(&f.market_id),
                GuardianRef::Address(guardian.clone())
            );

            let args: Vec<Val> = (f.market_id, Verdict::Yes).into_val(&f.env);
            auth(&f, &f.admin, "settle_dispute", args.clone());
            assert!(f
                .resolver
                .try_settle_dispute(&f.market_id, &Verdict::Yes)
                .is_err());
            assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Disputed);

            auth(&f, &guardian, "settle_dispute", args);
            f.resolver.settle_dispute(&f.market_id, &Verdict::Yes);
            assert_eq!(
                f.market_core.get_market(&f.market_id).status,
                MarketStatus::Resolved(market_core::Outcome::Yes)
            );
        }

        #[test]
        fn large_market_settle_dispute_is_scheduled_and_freezes_expiry() {
            let d = dispute_fixture(false);
            open(&d);
            let f = &d.f;
            f.env.set_auths(&[]);
            let members = new_members(f, 1);
            let id = committee(f, &f.admin, &members, 1);
            set_veto(f, Some(veto_cfg(f, id, true)));

            let args: Vec<Val> = (f.market_id, Verdict::Yes).into_val(&f.env);
            auth(f, &f.admin, "settle_dispute", args);
            f.resolver.settle_dispute(&f.market_id, &Verdict::Yes);
            assert_eq!(f.resolver.state(&f.market_id), ResolutionState::Disputed);
            assert_eq!(
                f.resolver
                    .pending_guardian_act(&f.market_id)
                    .unwrap()
                    .detail,
                GuardianActDetail::Verdict(Verdict::Yes)
            );

            // The escalation timeout (1_000 after the dispute) passes while the
            // ruling waits; expiry cannot pre-empt it.
            let opened = f.env.ledger().timestamp();
            f.env.ledger().set_timestamp(opened + 1_000);
            assert_eq!(
                f.resolver.try_expire_dispute(&f.market_id),
                Err(Ok(Error::GuardianActPending))
            );
            f.env.ledger().set_timestamp(opened + DELAY);
            let minted = sets_minted(f);
            assert!(f.resolver.execute_guardian_act(&f.market_id));
            assert!(emitted(
                f,
                &GuardianActExecuted {
                    market_id: f.market_id,
                    kind: GuardianActionKind::SettleDispute,
                    reason: None,
                    verdict: Some(Verdict::Yes),
                    sets_minted: minted,
                    at: opened + DELAY,
                }
            ));
            assert_eq!(
                status(&d),
                MarketStatus::Resolved(market_core::Outcome::Yes)
            );
        }

        #[test]
        fn set_veto_config_is_admin_only_and_bounded() {
            let f = unrevealed_past_grace();
            let members = new_members(&f, 1);
            let id = committee(&f, &f.admin, &members, 1);
            let ok = VetoConfig {
                committee_id: id,
                threshold_sets: 0,
                delay_secs: MAX_GUARDIAN_DELAY,
            };
            let outsider = Address::generate(&f.env);
            auth(
                &f,
                &outsider,
                "set_veto_config",
                (Some(ok.clone()),).into_val(&f.env),
            );
            assert!(f.resolver.try_set_veto_config(&Some(ok.clone())).is_err());

            for bad in [
                VetoConfig {
                    delay_secs: 0,
                    ..ok.clone()
                },
                VetoConfig {
                    delay_secs: MAX_GUARDIAN_DELAY + 1,
                    ..ok.clone()
                },
                VetoConfig {
                    threshold_sets: -1,
                    ..ok.clone()
                },
            ] {
                let arg = Some(bad);
                auth(
                    &f,
                    &f.admin,
                    "set_veto_config",
                    (arg.clone(),).into_val(&f.env),
                );
                assert_eq!(
                    f.resolver.try_set_veto_config(&arg),
                    Err(Ok(Error::InvalidVetoConfig))
                );
            }
            let unknown = Some(VetoConfig {
                committee_id: id + 1,
                ..ok.clone()
            });
            auth(
                &f,
                &f.admin,
                "set_veto_config",
                (unknown.clone(),).into_val(&f.env),
            );
            assert_eq!(
                f.resolver.try_set_veto_config(&unknown),
                Err(Ok(Error::CommitteeNotFound))
            );

            set_veto(&f, Some(ok.clone()));
            assert_eq!(f.resolver.veto_config(), Some(ok));
            set_veto(&f, None);
            assert_eq!(f.resolver.veto_config(), None);
        }
    }
}

#[cfg(test)]
fn bytes_to_vec(bytes: &Bytes) -> std::vec::Vec<u8> {
    let mut out = std::vec![0u8; bytes.len() as usize];
    bytes.copy_into_slice(&mut out);
    out
}

/// Proves the shared `oracledesk-types` definitions encode byte-for-byte the
/// same as the types `contractimport!` generates from the vendored
/// `market_core.wasm` spec. If a field or variant is ever renamed on one side
/// only, this fails instead of silently changing the cross-contract ABI.
#[cfg(test)]
mod shared_types {
    use super::*;
    use soroban_sdk::xdr::ToXdr;

    #[test]
    fn shared_types_are_byte_identical_to_imported_wasm_types() {
        let env = Env::default();
        for (shared, imported) in [
            (Outcome::Yes, market_core::Outcome::Yes),
            (Outcome::No, market_core::Outcome::No),
        ] {
            assert_eq!(shared.to_xdr(&env), imported.to_xdr(&env));
        }
        for (shared, imported) in [
            (
                oracledesk_types::Category::Crypto,
                market_core::Category::Crypto,
            ),
            (
                oracledesk_types::Category::Macro,
                market_core::Category::Macro,
            ),
            (
                oracledesk_types::Category::Geopolitics,
                market_core::Category::Geopolitics,
            ),
            (
                oracledesk_types::Category::Sports,
                market_core::Category::Sports,
            ),
            (
                oracledesk_types::Category::Culture,
                market_core::Category::Culture,
            ),
            (
                oracledesk_types::Category::Other,
                market_core::Category::Other,
            ),
        ] {
            assert_eq!(shared.to_xdr(&env), imported.to_xdr(&env));
        }
        assert_eq!(
            oracledesk_types::MarketStatus::Resolved(Outcome::Yes).to_xdr(&env),
            market_core::MarketStatus::Resolved(market_core::Outcome::Yes).to_xdr(&env)
        );
        assert_eq!(
            oracledesk_types::MarketStatus::Void.to_xdr(&env),
            market_core::MarketStatus::Void.to_xdr(&env)
        );
    }
}

/// Pins the exact bytes behind every legacy `resolution_hash`. A change to
/// field names, variant names or soroban-sdk's `to_xdr` encoding changes these
/// hashes and strands every unrevealed market, so a failure here must never be
/// "fixed" by editing the vectors: add a new `ResolutionSpec` variant instead
/// (see `docs/adr/0004-spec-versioning.md`).
#[cfg(test)]
mod golden {
    use super::*;
    use std::{format, string::String};

    const G1: &str = "GBAKBHXK7SV7C3HGY3DDYB4QWUEGL52SEF6OO77LAD672JVXD4QCYJLF";
    const G2: &str = "GCKBJQ6633JFYSFV6HHF2FQUN4QUX5PVE63PODYIKO2CE3RCXAF5NZCW";
    const G3: &str = "GAJ7BAGE252F636J2HNCRCSFLALJRBY3YQK6DE7Q7DWZECWIR2VOTYZL";
    const C1: &str = "CC3KU5TWAATOBXLWIV4ZTXNEM44VIOY3ZTR7KTJTBOOBP7YIXMCDSWDJ";
    const C2: &str = "CCILJXZCHKAIBTMJ7NSQE756OGLKTOYNSWNNZXWAYZZA4ECAUEC2CNVF";
    const C3: &str = "CCAMJLLDELRB4PCMI5Z526NOEPM7IMUUY2MX6ERSUFOTQBALUGEXCREV";

    fn signers(env: &Env, keys: &[&str], threshold: u32, dispute_window: u64) -> ResolutionSpec {
        let mut signers = Vec::new(env);
        for key in keys {
            signers.push_back(Address::from_str(env, key));
        }
        ResolutionSpec::Signers(SignerConfig {
            signers,
            threshold,
            dispute_window,
        })
    }

    fn price(
        env: &Env,
        asset: OracleAsset,
        threshold: i128,
        direction: PriceDirection,
        max_staleness: u64,
    ) -> ResolutionSpec {
        ResolutionSpec::Price(PriceConfig {
            reflector: Address::from_str(env, C1),
            asset,
            threshold,
            direction,
            max_staleness,
        })
    }

    fn hex_of(env: &Env, spec: &ResolutionSpec) -> String {
        let hash: BytesN<32> = env.crypto().sha256(&spec.clone().to_xdr(env)).into();
        hash.to_array().iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn golden_legacy_signer_spec_hashes() {
        let env = Env::default();
        let vectors = [
            (
                signers(&env, &[G1], 1, 5),
                "b935a3beeebdbf7b9defc916410f19a1740a3920623230152e41a812b6f141c4",
            ),
            (
                signers(&env, &[G1, G2, G3], 2, 3_600),
                "4373448f97b0dd998a70efd9a1bfd3b3b8639bebaf682d9fc083c11f248a99ee",
            ),
        ];
        for (spec, expected) in vectors {
            assert_eq!(hex_of(&env, &spec), expected);
        }
    }

    /// `Vec` order is part of the XDR, so the same signer set in another
    /// order is a different commitment. Off-chain tooling (the market-maker's
    /// `agents/core/spec.ts`, `scripts/seed-market.sh`) must hash and reveal
    /// one canonical order: lexicographic strkey.
    #[test]
    fn signer_spec_hash_depends_on_signer_order() {
        let env = Env::default();
        let declared = hex_of(&env, &signers(&env, &[G1, G2, G3], 2, 3_600));
        let canonical = hex_of(&env, &signers(&env, &[G3, G1, G2], 2, 3_600));
        assert_eq!(
            declared,
            "4373448f97b0dd998a70efd9a1bfd3b3b8639bebaf682d9fc083c11f248a99ee"
        );
        assert_ne!(declared, canonical);
    }

    #[test]
    fn golden_legacy_price_spec_hashes() {
        let env = Env::default();
        let xlm = || OracleAsset::Other(Symbol::new(&env, "XLM"));
        let asset = |id: &str| OracleAsset::Stellar(Address::from_str(&env, id));
        let vectors = [
            (
                price(&env, xlm(), 2_000, PriceDirection::Above, 10),
                "b6f2458326d5f76bd9b53a93a103ea6c0fed7129c5496e91e3faef9a9a23d469",
            ),
            (
                price(&env, asset(C2), 100, PriceDirection::AtOrAbove, 300),
                "fa4cb1bbf39e94a2e699906ddd7228bd0b23ff8c4e968828485dcf3c644dadc2",
            ),
            (
                price(&env, xlm(), 0, PriceDirection::Below, 600),
                "0236202a346acee0cc18c7c47e4e31b67efa559dc2ff6ac66783f9ea5254f03d",
            ),
            (
                price(
                    &env,
                    asset(C3),
                    7_500_000_000_000,
                    PriceDirection::AtOrBelow,
                    86_400,
                ),
                "c9e1a0fb8443cdf1ea0190af347ff45f54bec12499f3b5111ff81b96b4794570",
            ),
        ];
        for (spec, expected) in vectors {
            assert_eq!(hex_of(&env, &spec), expected);
        }
    }

    /// V2 golden vector, re-derived independently from raw XDR (no Soroban) in
    /// `scripts/spec-hash` tests. The ledger network id is fixed explicitly so
    /// the vector never depends on the test `Env` default.
    #[test]
    fn golden_v2_spec_hash() {
        use soroban_sdk::testutils::Ledger;
        let env = Env::default();
        let testnet_id: BytesN<32> = env
            .crypto()
            .sha256(&Bytes::from_slice(
                &env,
                b"Test SDF Network ; September 2015",
            ))
            .into();
        env.ledger().set_network_id(testnet_id.to_array());
        let spec = ResolutionSpecV2 {
            version: 2,
            network_id: env.ledger().network_id(),
            market_core: Address::from_str(&env, C2),
            salt: BytesN::from_array(&env, &core::array::from_fn(|i| i as u8 + 1)),
            rule: signers(&env, &[G1], 1, 5),
        };
        let hash = spec_v2_hash(&env, &spec);
        assert_eq!(
            hash.to_array()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "27e995544f9f631be41177890b7a1be7e17c667e4e531aa08e5089dd899566ae"
        );
    }

    /// Shared byte-for-byte with `agents/core/attestation.test.ts`: the Rust
    /// contract and the TypeScript signer must build the identical message.
    #[test]
    fn golden_attestation_message_and_signature() {
        use ed25519_dalek::Signer;
        use soroban_sdk::testutils::Ledger;
        let env = Env::default();
        let testnet_id: BytesN<32> = env
            .crypto()
            .sha256(&Bytes::from_slice(
                &env,
                b"Test SDF Network ; September 2015",
            ))
            .into();
        env.ledger().set_network_id(testnet_id.to_array());
        let resolver_id = env.register_at(
            &Address::from_str(&env, C1),
            Resolver,
            (
                Address::from_str(&env, G1),
                Address::from_str(&env, C2),
                Address::from_str(&env, G1),
            ),
        );
        let spec_hash = BytesN::from_array(&env, &core::array::from_fn(|i| 0xa0 + i as u8));

        let message = env.as_contract(&resolver_id, || {
            Resolver::attestation_message(&env, 7, 3, &Outcome::No, &spec_hash)
        });
        let message_hex: String = bytes_to_vec(&message)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(message_hex, "6f7261636c656465736b2d6174746573742d7631cee0302d59844d32bdca915c8203dd44b33fbb7edc19051ea37abedf28ecd4720000001200000001b6aa76760026e0dd76457999dda46739543b1bcce3f54d330b9c17ff08bb043900000000000000070000000301a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf");

        let signing = ed25519_dalek::SigningKey::from_bytes(&core::array::from_fn(|i| i as u8));
        let signature_hex: String = signing
            .sign(&bytes_to_vec(&message))
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(signature_hex, "3f7bfc9882bbe894518d059b50326069523358f3da1d74b7ed90b8b395862367155ae6ac7934b3ae610e21c3dd595b7d99c2ab122037918917c96543c0cde002");
    }

    /// Issue #326: v1 and v2 attestation messages and signatures for every
    /// outcome, checked against `docs/vectors/attest-v2.json`, which
    /// `agents/core/attestation.test.ts` reads too.
    #[test]
    fn golden_attestation_message_and_signature_v2() {
        use ed25519_dalek::Signer;
        use soroban_sdk::testutils::Ledger;
        let json = include_str!("../../../docs/vectors/attest-v2.json");
        let field = |obj: &str, key: &str| -> std::string::String {
            let tag = format!("\"{key}\": ");
            let start = obj.find(&tag).unwrap_or_else(|| panic!("missing {key}")) + tag.len();
            let rest = &obj[start..];
            let end = rest.find([',', '\n', '}']).unwrap();
            rest[..end].trim().trim_matches('"').into()
        };
        let body = &json[json.find("\"vectors\"").unwrap()..];
        let mut checked = 0;
        for obj in body.split('{').skip(1) {
            let env = Env::default();
            let testnet_id: BytesN<32> = env
                .crypto()
                .sha256(&Bytes::from_slice(
                    &env,
                    field(obj, "network_passphrase").as_bytes(),
                ))
                .into();
            env.ledger().set_network_id(testnet_id.to_array());
            let resolver_id = env.register_at(
                &Address::from_str(&env, &field(obj, "resolver")),
                Resolver,
                (
                    Address::from_str(&env, G1),
                    Address::from_str(&env, C2),
                    Address::from_str(&env, G1),
                ),
            );
            let spec_hash = BytesN::from_array(&env, &core::array::from_fn(|i| 0xa0 + i as u8));
            let market_id: u64 = field(obj, "market_id").parse().unwrap();
            let round: u32 = field(obj, "round").parse().unwrap();
            let outcome = match field(obj, "outcome").as_str() {
                "Yes" => AttestedOutcome::Yes,
                "No" => AttestedOutcome::No,
                _ => AttestedOutcome::Invalid,
            };
            let message = env.as_contract(&resolver_id, || match field(obj, "version").as_str() {
                "1" => Resolver::attestation_message(
                    &env,
                    market_id,
                    round,
                    &outcome.to_market().unwrap(),
                    &spec_hash,
                ),
                _ => Resolver::attestation_message_v2(&env, market_id, round, &outcome, &spec_hash),
            });
            let hex = |b: &[u8]| -> std::string::String {
                b.iter().map(|x| format!("{x:02x}")).collect()
            };
            assert_eq!(hex(&bytes_to_vec(&message)), field(obj, "message_hex"));
            let signing = ed25519_dalek::SigningKey::from_bytes(&core::array::from_fn(|i| i as u8));
            assert_eq!(
                hex(signing.verifying_key().as_bytes()),
                field(obj, "pubkey")
            );
            assert_eq!(
                hex(&signing.sign(&bytes_to_vec(&message)).to_bytes()),
                field(obj, "sig_hex")
            );
            checked += 1;
        }
        assert_eq!(checked, 5, "two v1 and three v2 vectors");
    }

    #[contracttype]
    #[derive(Clone)]
    struct DeclaredAlphabetically {
        alpha: u32,
        beta: u32,
    }

    #[contracttype]
    #[derive(Clone)]
    struct DeclaredReversed {
        beta: u32,
        alpha: u32,
    }

    /// `#[contracttype]` structs encode as an `ScMap` keyed by field *name*,
    /// so declaration order is irrelevant but renaming a field changes the hash.
    #[test]
    fn xdr_encoding_depends_on_field_names_not_declaration_order() {
        let env = Env::default();
        let a = DeclaredAlphabetically { alpha: 1, beta: 2 }.to_xdr(&env);
        let b = DeclaredReversed { beta: 2, alpha: 1 }.to_xdr(&env);
        assert_eq!(a, b);
    }

}
