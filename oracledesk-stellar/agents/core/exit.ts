/**
 * Per-position exit policy for the trader (#342).
 *
 * `evaluateExit` is a pure function of one held position: it returns `hold`
 * or `exit(sharesToSell, reason)` under four rules (take-profit, stop-loss,
 * edge reversal and pre-close de-risking). `sizeExit` then turns the share
 * target into exact `sell_v2` arguments on the constant-product curve,
 * clamped to the treasury's price policy. Everything is bigint; no float
 * enters a size.
 *
 * Conventions:
 *  - `fairBps` is the fair YES probability (the trader's `fairValueBps`);
 *    the held side's fair value is derived from it.
 *  - `costBasis` is the collateral spent on the `shares` still held (average
 *    cost, fees included). `costBasis <= 0` means unknown: take-profit and
 *    stop-loss are then off, the belief-driven rules still run.
 *  - The mark-to-exit value is what selling all `shares` would return
 *    (`collateralOutForShares`, net of the sell fee), never the mid price.
 *    A position the pool cannot absorb whole has no such mark; take-profit
 *    and stop-loss are then off for it.
 *  - A void market settles at `(yes + no) / 2`; `voidBps` (the probability
 *    of that) is added to the estimate's uncertainty.
 */
import {
  BPS,
  MathError,
  calcSell,
  collateralOutForShares,
  priceAfterSell,
  priceYesBps,
  sellWithinLimit,
  type SellQuote,
} from "./fpmm.js";
import { sizeSell, type PoolView, type SizingParams } from "./sizing.js";

export type ExitReason = "take_profit" | "stop_loss" | "edge_reversal" | "pre_close";

export interface ExitParams {
  /** Exit everything once the exit value is this far above cost (bps of cost). 0 disables. */
  takeProfitBps: bigint;
  /** Exit everything once the exit value is this far below cost (bps of cost). 0 disables. */
  stopLossBps: bigint;
  /** Edge reversal: held-side `fair + uncertainty < price - reversalBps`. */
  reversalBps: bigint;
  /** Pre-close window: within this many seconds of close, reduce. 0 disables. */
  preCloseSecs: bigint;
  /** Share of the position (bps) kept through close once the window opens. */
  preCloseKeepFraction: bigint;
  /** Stop-loss needs the belief to have moved this far below the entry price. */
  hysteresisBps: bigint;
  /** No new exit on the position within this many seconds of the last one (pre-close excepted). */
  cooldownSecs: bigint;
  /** `sizeSell` buffer used by edge reversal (default 0). */
  reversalBufferBps?: bigint;
}

export interface PositionView {
  outcome: "Yes" | "No";
  /** Shares of `outcome` the trader holds and may sell. */
  shares: bigint;
  /** Collateral spent on those shares; `<= 0` means unknown. */
  costBasis: bigint;
  pool: PoolView;
  /** Fair YES probability (bps). */
  fairBps: bigint;
  uncertaintyBps: bigint;
  /** Probability the market voids (bps), counted as uncertainty. */
  voidBps?: bigint;
  /** Market close (unix seconds). */
  closeTime: bigint;
  now: bigint;
  lastExitAt?: bigint;
  /**
   * Shares held when the pre-close window opened. The keep fraction applies
   * to this base, so a reduction split over several ticks (impact clamp)
   * converges instead of shrinking geometrically. Defaults to `shares`.
   */
  preCloseBaseShares?: bigint;
}

export type ExitDecision =
  | { kind: "hold"; reason: string }
  | { kind: "exit"; sharesToSell: bigint; reason: ExitReason };

/** The treasury `PricePolicy` fields an exit must respect. */
export interface TreasuryPricePolicy {
  minSellPriceBps: bigint;
  maxImpactBps: bigint;
  maxSlippageBps: bigint;
}

export interface ExitSizingParams {
  /** Stay this far inside the treasury's `max_impact_bps`. */
  impactMarginBps: bigint;
  /** `max_shares_in = expected × (BPS + slippage) / BPS` (capped by the policy's `max_slippage_bps`). */
  slippageBps: bigint;
  /** `limit_price_bps = held fair − uncertainty − tolerance`. */
  limitToleranceBps: bigint;
  /** A clamped exit smaller than this holds (`impact_limited`) and retries next tick. */
  minExitStroops: bigint;
  deadlineSecs: bigint;
}

export interface SizedExit {
  outcome: "Yes" | "No";
  /** What the evaluator asked for. */
  targetShares: bigint;
  /** Shares the sale is expected to consume (`calcSell` at `collateralOut`). */
  sharesIn: bigint;
  collateralOut: bigint;
  maxSharesIn: bigint;
  limitPriceBps: bigint;
  /** Held-outcome price before and after (bps). */
  priceBeforeBps: bigint;
  priceAfterBps: bigint;
  deadline: bigint;
  /** True when the impact clamp or the limit floor cut the sale below the target. */
  clamped: boolean;
}

export type ExitSizing =
  | { kind: "sell"; sized: SizedExit }
  | {
      kind: "hold";
      reason: "price_out_of_band" | "impact_limited" | "below_fair_floor" | "no_shares";
    };

/** Average-cost basis of one held side, as persisted by the trader. */
export interface PositionBasis {
  sharesBought: bigint;
  collateralSpent: bigint;
  /** Initialised from a TWAP mark rather than recorded fills. */
  approx?: boolean;
}

function orient(pool: PoolView, outcome: "Yes" | "No"): [bigint, bigint] {
  return outcome === "Yes" ? [pool.reserveYes, pool.reserveNo] : [pool.reserveNo, pool.reserveYes];
}

/** Current price of `outcome` (bps), as market-core's `get_price` reports it. */
export function heldPriceBps(pool: PoolView, outcome: "Yes" | "No"): bigint {
  const yes = priceYesBps(pool.reserveYes, pool.reserveNo);
  return outcome === "Yes" ? yes : BPS - yes;
}

/** Fair value of `outcome` (bps) from the fair YES probability. */
export function heldFairBps(fairYesBps: bigint, outcome: "Yes" | "No"): bigint {
  return outcome === "Yes" ? fairYesBps : BPS - fairYesBps;
}

/** What selling all `shares` would return now, net of the fee; undefined when unpriceable. */
export function exitValue(
  pool: PoolView,
  outcome: "Yes" | "No",
  shares: bigint,
): bigint | undefined {
  if (shares <= 0n) return 0n;
  const [sold, other] = orient(pool, outcome);
  try {
    return collateralOutForShares(sold, other, shares, pool.feeBps);
  } catch (err) {
    if (err instanceof MathError) return undefined;
    throw err;
  }
}

function validate(p: PositionView, x: ExitParams): void {
  const bps = (v: bigint) => v >= 0n && v <= BPS;
  if (
    p.shares < 0n ||
    !bps(p.fairBps) ||
    p.uncertaintyBps < 0n ||
    (p.voidBps !== undefined && !bps(p.voidBps)) ||
    x.takeProfitBps < 0n ||
    x.stopLossBps < 0n ||
    x.reversalBps < 0n ||
    x.preCloseSecs < 0n ||
    !bps(x.preCloseKeepFraction) ||
    x.hysteresisBps < 0n ||
    x.cooldownSecs < 0n ||
    (x.reversalBufferBps !== undefined && x.reversalBufferBps < 0n)
  ) {
    throw new RangeError("invalid exit inputs");
  }
}

const PRIORITY: ExitReason[] = ["stop_loss", "take_profit", "edge_reversal", "pre_close"];

/**
 * Decides whether to reduce one held position. When several rules fire the
 * largest reduction wins (ties go to stop-loss, take-profit, edge reversal,
 * pre-close in that order). Never asks for more than `shares`.
 */
export function evaluateExit(p: PositionView, x: ExitParams): ExitDecision {
  validate(p, x);
  if (p.shares === 0n) return { kind: "hold", reason: "no_position" };
  if (p.now >= p.closeTime) return { kind: "hold", reason: "market_closed" };
  // Undefined when the pool cannot absorb the whole position (it would need
  // more than the other reserve): the PnL rules then have no mark and stay
  // off, while the belief- and clock-driven rules still run.
  const value = exitValue(p.pool, p.outcome, p.shares);

  const price = heldPriceBps(p.pool, p.outcome);
  const fair = heldFairBps(p.fairBps, p.outcome);
  const uncertainty = p.uncertaintyBps + (p.voidBps ?? 0n);
  const cost = p.costBasis;
  const fired = new Map<ExitReason, bigint>();

  if (cost > 0n && value !== undefined) {
    const gainScaled = (value - cost) * BPS;
    // Average entry price per share, bps.
    const entryBps = (cost * BPS) / p.shares;
    if (
      x.stopLossBps > 0n &&
      gainScaled <= -x.stopLossBps * cost &&
      fair < entryBps - x.hysteresisBps
    ) {
      fired.set("stop_loss", p.shares);
    }
    if (x.takeProfitBps > 0n && gainScaled >= x.takeProfitBps * cost) {
      fired.set("take_profit", p.shares);
    }
  }

  if (fair + uncertainty < price - x.reversalBps) {
    const params: SizingParams = {
      kellyFractionNumerator: 1n,
      kellyFractionDenominator: 1n,
      bufferBps: x.reversalBufferBps ?? 0n,
      slippageBps: 0n,
      minTradeStroops: 0n,
    };
    const holdings = p.outcome === "Yes" ? { yes: p.shares, no: 0n } : { yes: 0n, no: p.shares };
    const sized = sizeSell(
      p.pool,
      p.outcome,
      holdings,
      { fairYesBps: p.fairBps, uncertaintyBps: uncertainty },
      params,
    );
    if (sized && sized.expectedSharesIn > 0n) fired.set("edge_reversal", sized.expectedSharesIn);
  }

  if (x.preCloseSecs > 0n && p.closeTime - p.now <= x.preCloseSecs) {
    const base = p.preCloseBaseShares ?? p.shares;
    const keep = (base * x.preCloseKeepFraction) / BPS;
    if (p.shares > keep) fired.set("pre_close", p.shares - keep);
  }

  const cooling = p.lastExitAt !== undefined && p.now - p.lastExitAt < x.cooldownSecs;
  let best: { reason: ExitReason; shares: bigint } | undefined;
  for (const reason of PRIORITY) {
    const shares = fired.get(reason);
    if (shares === undefined) continue;
    // The cool-down holds every rule but pre-close, which is driven by the
    // clock and must finish before close.
    if (cooling && reason !== "pre_close") continue;
    if (!best || shares > best.shares) best = { reason, shares };
  }
  if (!best) return { kind: "hold", reason: cooling && fired.size > 0 ? "cooldown" : "no_trigger" };
  const sharesToSell = best.shares < p.shares ? best.shares : p.shares;
  return { kind: "exit", sharesToSell, reason: best.reason };
}

/**
 * The exact `collateral_out` for selling at most `shares`: the inverse
 * (`collateralOutForShares`) checked against `calcSell`, and walked down
 * when the inverse's rounding would need more than `shares`.
 */
export function collateralForExit(
  pool: PoolView,
  outcome: "Yes" | "No",
  shares: bigint,
): { collateralOut: bigint; quote: SellQuote } | undefined {
  if (shares <= 0n) return undefined;
  const [sold, other] = orient(pool, outcome);
  const quoteAt = (c: bigint): SellQuote | undefined => {
    if (c <= 0n) return undefined;
    try {
      return calcSell(sold, other, c, pool.feeBps);
    } catch (err) {
      if (err instanceof MathError) return undefined;
      throw err;
    }
  };
  let start: bigint;
  try {
    start = collateralOutForShares(sold, other, shares, pool.feeBps);
  } catch (err) {
    if (err instanceof MathError) return undefined;
    throw err;
  }
  const first = quoteAt(start);
  if (first && first.sharesIn <= shares) return { collateralOut: start, quote: first };
  // Largest c < start with calcSell(c).sharesIn <= shares (sharesIn grows with c).
  let lo = 0n;
  let hi = start - 1n;
  while (lo < hi) {
    const mid = (lo + hi + 1n) / 2n;
    const q = quoteAt(mid);
    if (q && q.sharesIn <= shares) lo = mid;
    else hi = mid - 1n;
  }
  const q = quoteAt(lo);
  return q && q.sharesIn <= shares ? { collateralOut: lo, quote: q } : undefined;
}

/**
 * Sizes `sharesToSell` into `sell_v2` arguments. The sale is clamped (binary
 * search downward over shares) until the price moves by at most
 * `maxImpactBps − impactMarginBps` and the average execution price stays at
 * or above the limit floor `held fair − uncertainty − tolerance`. Holds when
 * the outcome trades below `minSellPriceBps` (the treasury would answer
 * `PriceOutOfBand`) or when the clamp leaves less than `minExitStroops`.
 */
export function sizeExit(
  p: PositionView,
  sharesToSell: bigint,
  policy: TreasuryPricePolicy,
  params: ExitSizingParams,
): ExitSizing {
  const target = sharesToSell < p.shares ? sharesToSell : p.shares;
  if (target <= 0n) return { kind: "hold", reason: "no_shares" };
  const before = heldPriceBps(p.pool, p.outcome);
  if (before < policy.minSellPriceBps) return { kind: "hold", reason: "price_out_of_band" };
  const yesBefore = priceYesBps(p.pool.reserveYes, p.pool.reserveNo);
  const impactBudget = policy.maxImpactBps - params.impactMarginBps;
  const floorRaw =
    heldFairBps(p.fairBps, p.outcome) -
    p.uncertaintyBps -
    (p.voidBps ?? 0n) -
    params.limitToleranceBps;
  const limit = floorRaw > 0n ? floorRaw : 0n;
  const isYes = p.outcome === "Yes";

  const impactOk = (q: SellQuote) => {
    const after = priceAfterSell(isYes, q);
    const moved = after > yesBefore ? after - yesBefore : yesBefore - after;
    return moved <= impactBudget;
  };
  const largest = (ok: (c: bigint, q: SellQuote) => boolean): bigint => {
    if (impactBudget < 0n) return 0n;
    let lo = 0n;
    let hi = target;
    while (lo < hi) {
      const mid = (lo + hi + 1n) / 2n;
      const r = collateralForExit(p.pool, p.outcome, mid);
      if (r && ok(r.collateralOut, r.quote)) lo = mid;
      else hi = mid - 1n;
    }
    return lo;
  };
  const shares = largest((c, q) => impactOk(q) && sellWithinLimit(c, q.sharesIn, limit));
  const r = shares > 0n ? collateralForExit(p.pool, p.outcome, shares) : undefined;
  if (!r || r.collateralOut < params.minExitStroops) {
    const impactOnly = largest((_c, q) => impactOk(q));
    const ro = impactOnly > 0n ? collateralForExit(p.pool, p.outcome, impactOnly) : undefined;
    const impactBinds = !ro || ro.collateralOut < params.minExitStroops;
    return { kind: "hold", reason: impactBinds ? "impact_limited" : "below_fair_floor" };
  }
  const slippage =
    params.slippageBps < policy.maxSlippageBps ? params.slippageBps : policy.maxSlippageBps;
  const withSlippage = (r.quote.sharesIn * (BPS + slippage)) / BPS;
  const maxSharesIn = withSlippage < p.shares ? withSlippage : p.shares;
  const yesAfter = priceAfterSell(isYes, r.quote);
  return {
    kind: "sell",
    sized: {
      outcome: p.outcome,
      targetShares: target,
      sharesIn: r.quote.sharesIn,
      collateralOut: r.collateralOut,
      maxSharesIn,
      limitPriceBps: limit,
      priceBeforeBps: before,
      priceAfterBps: isYes ? yesAfter : BPS - yesAfter,
      deadline: p.now + params.deadlineSecs,
      clamped: shares < target,
    },
  };
}

/** Basis after a confirmed buy of `shares` for `collateral`. */
export function basisAfterBuy(
  b: PositionBasis | undefined,
  shares: bigint,
  collateral: bigint,
): PositionBasis {
  return {
    sharesBought: (b?.sharesBought ?? 0n) + shares,
    collateralSpent: (b?.collateralSpent ?? 0n) + collateral,
    ...(b?.approx ? { approx: true } : {}),
  };
}

/** Basis after a confirmed sale of `sharesSold` (average cost: the basis shrinks pro rata). */
export function basisAfterSell(b: PositionBasis, sharesSold: bigint): PositionBasis {
  if (sharesSold >= b.sharesBought)
    return { sharesBought: 0n, collateralSpent: 0n, ...(b.approx ? { approx: true } : {}) };
  const released = (b.collateralSpent * sharesSold) / b.sharesBought;
  return {
    sharesBought: b.sharesBought - sharesSold,
    collateralSpent: b.collateralSpent - released,
    ...(b.approx ? { approx: true } : {}),
  };
}
