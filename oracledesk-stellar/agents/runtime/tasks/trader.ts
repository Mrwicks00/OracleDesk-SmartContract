/**
 * The trader as a runtime task: the body of the old bin/trader.ts main().
 *
 * For each candidate market: skip our own markets until the maker has
 * revealed them (and anything still "creating"); under that market's
 * advisory lock, decide, store the trace, quote, then submit a bounded
 * `agent_buy_v2` (intent recorded first, "done" after) and publish the
 * trace through the pending-trace queue.
 *
 * With an exit policy configured (#342, `EXIT_ENABLED`), every held position
 * is evaluated first, before any entry and in every mode that still allows
 * reductions (`Normal`, `AgentsHalted`, `Unwinding`): a sell trace is stored
 * and queued, then a bounded `agent_sell_v2` is submitted. A market exited
 * this tick, or within the exit cool-down, is not bought into.
 */
import { BPS } from "../../core/fpmm.js";
import {
  basisAfterBuy,
  basisAfterSell,
  evaluateExit,
  heldFairBps,
  sizeExit,
  type ExitParams,
  type ExitSizingParams,
  type PositionBasis,
  type PositionView,
} from "../../core/exit.js";
import { deltaBps, type Inventory } from "../../core/inventory.js";
import { decideTrade, decideTradeSized, type FairValueResult, type MarketState } from "../../core/strategy.js";
import type { CapsView, Holdings, SizingParams } from "../../core/sizing.js";
import { buildTrace, buildTraceV2, decisionHashBuy, type FairValueEstimate, type TraceStore } from "../../core/trace.js";
import {
  isDueDiligenceApproved,
  rejectChangedState,
  unavailableDueDiligence,
  type DueDiligenceVerdict,
} from "../../core/due-diligence.js";
import type { StellarAdapter, TreasuryMode } from "../../stellar/adapter.js";
import type { Task, TaskContext } from "../runtime.js";
import { publishPendingTraces, recordPendingTrace } from "./traces.js";

export interface TraderRiskInput {
  marketId: bigint;
  amount: bigint;
  priceBeforeBps: bigint;
  priceAfterBps: bigint;
  quotedShares: bigint;
  minSharesOut: bigint;
}

export interface TraderRiskCheck {
  (input: TraderRiskInput): Promise<{ violations: string[]; unverifiable: string[] }>;
}

export interface TraderCandidate {
  market: MarketState;
  fairValueBps: number;
  /** Estimate-specific uncertainty (#331); overrides `TraderDeps.uncertaintyBps`. */
  uncertaintyBps?: number;
  /** The full estimate, recorded in the buy trace for replay (#331). */
  fairValue?: FairValueResult;
  /** Close time of the ledger the market state was read at (unix secs). */
  ledgerCloseTime?: number;
  /** Creator address, when known (our treasury => one of our own markets). */
  creator?: string;
  questionHash?: string;
  /** Ledger the market state was read at, if known. */
  ledger?: number;
  holdings?: Holdings;
  caps?: CapsView;
  setsMinted?: bigint;
  inventory?: Inventory;
  /** Probability the market voids (bps); widens the exit policy's uncertainty. */
  voidBps?: number;
}

/** Exit policy settings (#342); see core/exit.ts. */
export interface TraderExitDeps {
  params: ExitParams;
  /** `deadlineSecs` comes from `TraderDeps.deadlineSecs`. */
  sizing: Omit<ExitSizingParams, "deadlineSecs">;
  /** TWAP window used to approximate the basis of a position held before the trader tracked it. */
  basisTwapSecs?: number;
}

export interface TraderDeps {
  adapter: Pick<StellarAdapter, "mode" | "agent" | "quoteBuy" | "agentBuyV2" | "publishTrace" | "publishDecisionTrace" | "agentBuyTraced">
    & Partial<Pick<StellarAdapter, "riskCaps" | "marketExposure" | "treasuryPosition" | "treasuryMode">>
    & Partial<Pick<StellarAdapter, "agentSellV2" | "quoteSell" | "pricePolicy" | "readMarket">>;
  traceStore: TraceStore;
  candidates: () => Promise<TraderCandidate[]>;
  /**
   * Every held treasury position, near-close markets included (#342).
   * Without it, exits are evaluated for the entry candidates that carry holdings.
   */
  heldCandidates?: () => Promise<TraderCandidate[]>;
  /** The exit policy; exits are off when unset. */
  exit?: TraderExitDeps;
  /** This deployment's treasury contract id (creator of our own markets). */
  treasury?: string;
  /** Contract ids recorded in v2 trade traces. */
  contracts?: { marketCore: string; treasury: string };
  minEdgeBps: number;
  tradeSizeStroops: bigint;
  slippageBps: bigint;
  sizingParams?: SizingParams;
  uncertaintyBps?: bigint;
  inventoryMaxDeltaBps?: bigint;
  deadlineSecs: number;
  /** Unix seconds. */
  nowSecs: () => number;
  /**
   * Must re-read and verify current on-chain state, metadata, commitments,
   * resolution viability, and applicable trust policy. Missing verifier
   * configuration rejects trades.
   */
  dueDiligence?: (marketId: bigint) => Promise<DueDiligenceVerdict>;
  riskCheck?: TraderRiskCheck;
}

export const TRADES = "trader.trades";
export const EVALUATED = "trader.markets";
/** Average-cost basis per held side, key `<market>:<Yes|No>` (#342). */
export const POSITIONS = "trader.positions";
/** Last exit and policy-rejection backoff per market (#342). */
export const EXITS = "trader.exits";

export interface StoredPosition extends PositionBasis {
  /** Shares held when the pre-close window opened. */
  preCloseBase?: bigint;
}

export interface ExitState {
  /** Unix seconds of the last confirmed exit. */
  lastExitAt?: number;
  /** No exit is attempted before this (unix seconds) after a policy rejection. */
  backoffUntil?: number;
}

/** Modes in which the treasury accepts `agent_sell_v2` (`AgentReduce`). */
const REDUCE_MODES: ReadonlySet<TreasuryMode> = new Set(["Normal", "AgentsHalted", "Unwinding"]);

/** Treasury price-policy rejections an exit backs off from instead of failing the task. */
const POLICY_REJECTIONS: readonly [number, string][] = [
  [24, "PriceOutOfBand"],
  [25, "PriceImpactExceeded"],
  [27, "SlippageExceeded"],
  [39, "MarketCoreSlippageExceeded"],
];

/** The treasury price-policy error a failed sell carries, if any. */
export function exitPolicyRejection(err: unknown): string | undefined {
  const text = err instanceof Error ? `${err.message} ${String((err as { cause?: unknown }).cause ?? "")}` : String(err);
  for (const [code, name] of POLICY_REJECTIONS) {
    if (new RegExp(`Error\\(Contract, #${code}\\)|\\b${name}\\b`).test(text)) return name;
  }
  return undefined;
}

async function verifyTrade(deps: TraderDeps, marketId: bigint, nowSecs: () => number): Promise<DueDiligenceVerdict> {
  return deps.dueDiligence
    ? deps.dueDiligence(marketId)
    : unavailableDueDiligence(marketId, nowSecs() * 1000);
}

/** The pre-chain-state demo pair (YES at 40% vs fair 60%). */
export async function fixtureCandidates(nowSecs: number): Promise<TraderCandidate[]> {
  return [{ market: { marketId: 0, question: "demo", yesBps: 4000, closeTime: nowSecs + 3600 }, fairValueBps: 6000 }];
}

export async function traderTick(deps: TraderDeps, ctx: TaskContext): Promise<void> {
  const live = deps.adapter.mode === "live";
  if (live) await publishPendingTraces(deps.adapter, ctx);
  // One mode read per tick. An adapter that cannot read it is treated as
  // Normal; the contract's own gate stays the backstop.
  const mode: TreasuryMode | undefined = deps.adapter.treasuryMode ? await deps.adapter.treasuryMode() : undefined;
  let fetched: TraderCandidate[] | undefined;
  const entryCandidates = async () => (fetched ??= await deps.candidates());
  // Exits first: they reduce exposure, so they also run under a drawdown halt.
  const exited = deps.exit && (mode === undefined || REDUCE_MODES.has(mode))
    ? await traderExits(deps, ctx, live, entryCandidates)
    : new Set<number>();
  // Entries open exposure: skip them unless the treasury is Normal.
  if (mode !== undefined && mode !== "Normal") {
    ctx.log.info("TRADER_SKIP_MODE", { mode });
    return;
  }
  const candidates = await entryCandidates();
  if (candidates.length === 0) ctx.log.info("TRADER_NO_MARKETS");
  for (const c of candidates) {
    if (ctx.signal.aborted) return;
    const { market, fairValueBps } = c;
    if (exited.has(market.marketId) || exitCoolingDown(deps, ctx, market.marketId)) {
      ctx.log.info("TRADER_SKIP_EXITED", { market: market.marketId });
      continue;
    }
    const directional = c.inventory && ((c.inventory.delta > 0n && fairValueBps > market.yesBps) ||
      (c.inventory.delta < 0n && fairValueBps < market.yesBps));
    if (c.inventory && directional && deps.inventoryMaxDeltaBps !== undefined &&
        deltaBps(c.inventory, c.inventory.floor > 0n ? c.inventory.floor : 1n) > deps.inventoryMaxDeltaBps) {
      ctx.log.info("TRADER_SKIP_INVENTORY_BAND", { market: market.marketId, delta: c.inventory.delta });
      continue;
    }
    const own = deps.treasury !== undefined && c.creator === deps.treasury;
    if (own && !ctx.locks.ownMarketTradable(market.marketId, c.questionHash)) {
      ctx.log.info("TRADER_SKIP_UNREVEALED", { market: market.marketId, status: ctx.locks.status(market.marketId) ?? "unknown" });
      continue;
    }
    await ctx.locks.withLock(market.marketId, async () => {
      ctx.state.set(EVALUATED, String(market.marketId), { at: ctx.now(), ledger: c.ledger, yesBps: market.yesBps });
      const pool = market.reserveYesStroops !== undefined && market.reserveNoStroops !== undefined && market.feeBps !== undefined
        ? {
            reserveYes: market.reserveYesStroops,
            reserveNo: market.reserveNoStroops,
            feeBps: BigInt(market.feeBps),
            setsMinted: c.setsMinted ?? 0n,
          }
        : undefined;
      const sized = pool && c.holdings && c.caps && deps.sizingParams
        ? decideTradeSized(
            market,
            pool,
            c.holdings,
            c.caps,
            {
              fairYesBps: BigInt(fairValueBps),
              uncertaintyBps: c.uncertaintyBps !== undefined ? BigInt(c.uncertaintyBps) : (deps.uncertaintyBps ?? 0n),
            },
            deps.sizingParams,
            deps.minEdgeBps,
          )
        : undefined;
      const decision = sized ?? decideTrade(market, fairValueBps, {
        minEdgeBps: deps.minEdgeBps,
        tradeSizeStroops: deps.tradeSizeStroops,
      });
      ctx.log.info("TRADER_DECISION", { market: market.marketId, action: decision.action, reasoning: decision.reasoning });
      if (decision.action === "skip") return;

      const outcome = { tag: decision.outcome!, values: undefined as void };
      const collateralIn = decision.collateralInStroops!;
      const quoted = await deps.adapter.quoteBuy({ market_id: BigInt(market.marketId), outcome, collateral_in: collateralIn });
      const minSharesOut = sized?.sizedBuy?.minSharesOut
        ?? (quoted * (BPS - deps.slippageBps)) / BPS;
      const limitPriceBps = sized?.sizing
        ? Number(sized.sizing.inputs.targetBps)
        : decision.outcome === "Yes" ? fairValueBps : Number(BPS) - fairValueBps;
      const deadline = BigInt(deps.nowSecs() + deps.deadlineSecs);
      ctx.log.info("TRADER_QUOTE", { quoted, minSharesOut, limitPriceBps, deadline });
      if (deps.riskCheck && live) {
        const risk = await deps.riskCheck({
          marketId: BigInt(market.marketId),
          amount: collateralIn,
          priceBeforeBps: BigInt(limitPriceBps),
          priceAfterBps: BigInt(limitPriceBps),
          quotedShares: quoted,
          minSharesOut,
        });
        if (risk.unverifiable.length > 0) ctx.log.warn("TRADER_RISK_UNVERIFIABLE", { market: market.marketId, reasons: risk.unverifiable });
        if (risk.violations.length > 0) {
          ctx.log.error("TRADER_RISK_VIOLATION", { market: market.marketId, reasons: risk.violations });
          await ctx.kill({ code: "risk", detail: risk.violations.join("; "), at: ctx.now() });
          return;
        }
      }
      if (ctx.signal.aborted) return;

      const verdict = await verifyTrade(deps, BigInt(market.marketId), deps.nowSecs);
      const approved = isDueDiligenceApproved(verdict, String(market.marketId), ctx.now());
      ctx.log.info("TRADER_DUE_DILIGENCE", { market: market.marketId, verdict });
      const v2 = approved
        ? buyTraceV2(deps, c, {
            reasoning: decision.reasoning,
            outcome: decision.outcome!,
            collateralIn,
            minSharesOut,
            extensions: { decision, sizing: sized?.sizing, dueDiligence: verdict, limitPriceBps },
          })
        : undefined;
      const built = v2 ?? buildTrace({
        agent: "trader",
        marketId: market.marketId,
        action: approved ? "buy" : "skip",
        reasoning: approved
          ? decision.reasoning
          : `trade rejected by due diligence: ${verdict.reasons.map((reason) => reason.code).join(", ")}`,
        inputs: { market, fairValueBps, ...(c.fairValue ? { fairValue: c.fairValue } : {}), decision, sizing: sized?.sizing, dueDiligence: verdict },
      });
      const { cid } = await deps.traceStore.put(built.hash, built.json);
      ctx.log.info("TRADER_TRACE", { trace: built.hash, cid });

      if (!approved) {
        if (live) {
          recordPendingTrace(ctx, {
            marketId: BigInt(market.marketId),
            action: "skip",
            traceHash: built.hash,
            cid,
          });
          await publishPendingTraces(deps.adapter, ctx);
        }
        return;
      }

      const key = `${market.marketId}:${built.hash}`;
      if (live) ctx.state.set(TRADES, key, { status: "intent", at: ctx.now() });
      const outcomeTag = decision.outcome === "Yes" ? 0 : 1;
      const decisionHash = decisionHashBuy({
        marketId: BigInt(market.marketId),
        outcome: decision.outcome!,
        collateralIn,
        minSharesOut,
        limitPriceBps,
        deadline,
      });
      let traceId: bigint | undefined;
      if (live) {
        recordPendingTrace(ctx, {
          marketId: BigInt(market.marketId),
          action: "buy",
          traceHash: built.hash,
          cid,
          decisionHash,
        });
        await publishPendingTraces(deps.adapter, ctx);
        traceId = ctx.state.get<{ traceId?: bigint }>("traces", `${BigInt(market.marketId)}:buy:${built.hash}`)?.traceId;
        if (traceId === undefined) throw new Error("trace was not published before trade");
      }
      const submission = await ctx.submit(async () => {
        const observedVerdict = await verifyTrade(deps, BigInt(market.marketId), deps.nowSecs);
        const finalVerdict = observedVerdict.stateFingerprint === verdict.stateFingerprint
          ? observedVerdict
          : rejectChangedState(observedVerdict);
        if (!isDueDiligenceApproved(finalVerdict, String(market.marketId), ctx.now())) {
          return { kind: "rejected" as const, verdict: finalVerdict };
        }
        const args = {
          market_id: BigInt(market.marketId),
          outcome,
          collateral_in: collateralIn,
          min_shares_out: minSharesOut,
          limit_price_bps: limitPriceBps,
          deadline,
        };
        return {
          kind: "submitted" as const,
          result: live && traceId !== undefined
            ? await deps.adapter.agentBuyTraced({
                agent: deps.adapter.agent,
                marketId: args.market_id,
                outcome: outcomeTag,
                collateralIn: args.collateral_in,
                minSharesOut: args.min_shares_out,
                limitPriceBps: args.limit_price_bps,
                deadline: args.deadline,
                traceId,
              })
            : await deps.adapter.agentBuyV2(args),
        };
      }, `buy:${key}`);
      if (submission.kind === "rejected") {
        const rejectedTrace = buildTrace({
          agent: "trader",
          marketId: market.marketId,
          action: "skip",
          reasoning: `trade rejected by final due-diligence recheck: ${submission.verdict.reasons.map((reason) => reason.code).join(", ")}`,
          inputs: { market, fairValueBps, decision, dueDiligence: submission.verdict },
        });
        const rejectedTraceStore = await deps.traceStore.put(rejectedTrace.hash, rejectedTrace.json);
        ctx.log.warn("TRADER_DUE_DILIGENCE_REJECTED", { market: market.marketId, verdict: submission.verdict });
        if (live) {
          recordPendingTrace(ctx, {
            marketId: BigInt(market.marketId),
            action: "skip",
            traceHash: rejectedTrace.hash,
            cid: rejectedTraceStore.cid,
          });
          await publishPendingTraces(deps.adapter, ctx);
        }
        return;
      }
      const result = submission.result;
      ctx.log.info("TRADER_BUY", { result });
      if (result.dryRun) return;
      ctx.state.set(TRADES, key, { status: "done", shares: result.value, traceId, at: ctx.now() });
      const posKey = `${market.marketId}:${decision.outcome}`;
      ctx.state.set<StoredPosition>(POSITIONS, posKey, {
        ...ctx.state.get<StoredPosition>(POSITIONS, posKey),
        ...basisAfterBuy(ctx.state.get<StoredPosition>(POSITIONS, posKey), result.value, collateralIn),
      });
    });
  }
}

/** True while `marketId` is inside the exit cool-down (no re-entry right after an exit). */
function exitCoolingDown(deps: TraderDeps, ctx: TaskContext, marketId: number): boolean {
  if (!deps.exit) return false;
  const last = ctx.state.get<ExitState>(EXITS, String(marketId))?.lastExitAt;
  return last !== undefined && BigInt(deps.nowSecs() - last) < deps.exit.params.cooldownSecs;
}

/**
 * Evaluates every held position and submits the exits it decides on.
 * Returns the markets an exit was attempted in this tick.
 */
async function traderExits(
  deps: TraderDeps,
  ctx: TaskContext,
  live: boolean,
  entryCandidates: () => Promise<TraderCandidate[]>,
): Promise<Set<number>> {
  const exited = new Set<number>();
  const a = deps.adapter;
  if (!a.agentSellV2 || !a.pricePolicy) {
    ctx.log.warn("TRADER_EXIT_UNAVAILABLE", { agentSellV2: Boolean(a.agentSellV2), pricePolicy: Boolean(a.pricePolicy) });
    return exited;
  }
  const held = deps.heldCandidates
    ? await deps.heldCandidates()
    : (await entryCandidates()).filter((c) => c.holdings && (c.holdings.yes > 0n || c.holdings.no > 0n));
  if (held.length === 0) return exited;
  // The treasury's price policy, once per tick.
  const p = await a.pricePolicy();
  const policy = { minSellPriceBps: p.minSellPriceBps, maxImpactBps: p.maxImpactBps, maxSlippageBps: p.maxSlippageBps };
  for (const c of held) {
    for (const outcome of ["Yes", "No"] as const) {
      if (ctx.signal.aborted) return exited;
      const shares = outcome === "Yes" ? c.holdings?.yes : c.holdings?.no;
      if (shares === undefined || shares <= 0n) continue;
      await ctx.locks.withLock(c.market.marketId, () => exitPosition(deps, ctx, live, c, outcome, shares, policy, exited));
    }
  }
  return exited;
}

async function exitPosition(
  deps: TraderDeps,
  ctx: TaskContext,
  live: boolean,
  c: TraderCandidate,
  outcome: "Yes" | "No",
  onChainShares: bigint,
  policy: { minSellPriceBps: bigint; maxImpactBps: bigint; maxSlippageBps: bigint },
  exited: Set<number>,
): Promise<void> {
  const x = deps.exit!;
  const a = deps.adapter;
  const m = c.market;
  const id = m.marketId;
  if (m.reserveYesStroops === undefined || m.reserveNoStroops === undefined || m.feeBps === undefined) {
    ctx.log.info("TRADER_EXIT_SKIP", { market: id, outcome, reason: "no_pool" });
    return;
  }
  const pool = { reserveYes: m.reserveYesStroops, reserveNo: m.reserveNoStroops, feeBps: BigInt(m.feeBps), setsMinted: c.setsMinted ?? 0n };
  const now = BigInt(deps.nowSecs());
  const posKey = `${id}:${outcome}`;
  let basis = ctx.state.get<StoredPosition>(POSITIONS, posKey);
  if (!basis) {
    // Shares the trader never bought in its own market are the maker's seed
    // inventory, which the inventory task manages.
    if (deps.treasury !== undefined && c.creator === deps.treasury) {
      ctx.log.info("TRADER_EXIT_SKIP", { market: id, outcome, reason: "own_market_inventory" });
      return;
    }
    basis = await initialBasis(deps, id, outcome, onChainShares);
    if (basis.collateralSpent > 0n) ctx.state.set<StoredPosition>(POSITIONS, posKey, basis);
  }
  const shares = basis.sharesBought < onChainShares ? basis.sharesBought : onChainShares;
  if (shares <= 0n) return;
  const costBasis = basis.sharesBought > 0n ? (basis.collateralSpent * shares) / basis.sharesBought : 0n;
  const exitState = ctx.state.get<ExitState>(EXITS, String(id)) ?? {};
  if (exitState.backoffUntil !== undefined && now < BigInt(exitState.backoffUntil)) {
    ctx.log.info("TRADER_EXIT_BACKOFF", { market: id, outcome, until: exitState.backoffUntil });
    return;
  }
  const closeTime = BigInt(m.closeTime);
  let preCloseBase = basis.preCloseBase;
  if (preCloseBase === undefined && x.params.preCloseSecs > 0n && closeTime - now <= x.params.preCloseSecs) {
    preCloseBase = shares;
    if (basis.collateralSpent > 0n) ctx.state.set<StoredPosition>(POSITIONS, posKey, { ...basis, preCloseBase });
  }
  const uncertaintyBps = c.uncertaintyBps !== undefined ? BigInt(c.uncertaintyBps) : (deps.uncertaintyBps ?? 0n);
  const view: PositionView = {
    outcome,
    shares,
    costBasis,
    pool,
    fairBps: BigInt(c.fairValueBps),
    uncertaintyBps,
    ...(c.voidBps !== undefined ? { voidBps: BigInt(c.voidBps) } : {}),
    closeTime,
    now,
    ...(exitState.lastExitAt !== undefined ? { lastExitAt: BigInt(exitState.lastExitAt) } : {}),
    ...(preCloseBase !== undefined ? { preCloseBaseShares: preCloseBase } : {}),
  };
  const decision = evaluateExit(view, x.params);
  ctx.log.info("TRADER_EXIT_DECISION", { market: id, outcome, decision });
  if (decision.kind === "hold") return;
  const sizing = sizeExit(view, decision.sharesToSell, policy, { ...x.sizing, deadlineSecs: BigInt(deps.deadlineSecs) });
  if (sizing.kind === "hold") {
    // impact_limited and friends: retry next tick (a TWAP-style unwind).
    ctx.log.info("TRADER_EXIT_HOLD", { market: id, outcome, reason: sizing.reason, decision });
    return;
  }
  const s = sizing.sized;
  const outcomeArg = { tag: outcome, values: undefined as void };
  if (a.quoteSell) {
    const quoted = await a.quoteSell({ market_id: BigInt(id), outcome: outcomeArg, collateral_out: s.collateralOut });
    if (quoted > s.maxSharesIn) {
      ctx.log.info("TRADER_EXIT_HOLD", { market: id, outcome, reason: "quote_moved", quoted, maxSharesIn: s.maxSharesIn });
      return;
    }
  }
  const fairHeld = heldFairBps(view.fairBps, outcome);
  const built = buildTrace({
    agent: "trader",
    marketId: id,
    action: "sell",
    reasoning:
      `exit (${decision.reason}): sell ~${s.sharesIn} ${outcome} shares for ${s.collateralOut} stroops; ` +
      `price ${s.priceBeforeBps}->${s.priceAfterBps} bps vs fair ${fairHeld} ± ${uncertaintyBps} bps` +
      (s.clamped ? "; clamped by the impact limit or the fair-value floor" : ""),
    inputs: {
      position: { ...view, approxBasis: basis.approx ?? false },
      decision,
      sizing: s,
      policy,
      ...(c.fairValue ? { fairValue: c.fairValue } : {}),
    },
  });
  const { cid } = await deps.traceStore.put(built.hash, built.json);
  ctx.log.info("TRADER_TRACE", { trace: built.hash, cid, action: "sell" });
  const key = `sell:${id}:${built.hash}`;
  if (live) {
    ctx.state.set(TRADES, key, { status: "intent", at: ctx.now() });
    recordPendingTrace(ctx, { marketId: BigInt(id), action: "sell", traceHash: built.hash, cid });
    await publishPendingTraces(a, ctx);
  }
  exited.add(id);
  let result;
  try {
    result = await ctx.submit(
      () =>
        a.agentSellV2!({
          market_id: BigInt(id),
          outcome: outcomeArg,
          collateral_out: s.collateralOut,
          max_shares_in: s.maxSharesIn,
          limit_price_bps: Number(s.limitPriceBps),
          deadline: s.deadline,
        }),
      key,
    );
  } catch (err) {
    const rejection = exitPolicyRejection(err);
    if (!rejection) throw err;
    // A policy rejection is a hold with backoff, not a task failure.
    ctx.state.set<ExitState>(EXITS, String(id), { ...exitState, backoffUntil: Number(now + x.params.cooldownSecs) });
    if (live) ctx.state.set(TRADES, key, { status: "rejected", rejection, at: ctx.now() });
    ctx.log.warn("TRADER_EXIT_REJECTED", { market: id, outcome, rejection, decision });
    return;
  }
  ctx.log.info("TRADER_SELL", { market: id, outcome, reason: decision.reason, result });
  if (result.dryRun) return;
  ctx.state.set<StoredPosition>(POSITIONS, posKey, {
    ...basisAfterSell(basis, result.value),
    ...(preCloseBase !== undefined ? { preCloseBase } : {}),
  });
  ctx.state.set<ExitState>(EXITS, String(id), { lastExitAt: Number(now) });
  ctx.state.set(TRADES, key, { status: "done", sharesIn: result.value, collateralOut: s.collateralOut, at: ctx.now() });
}

/**
 * Basis for a position the trader holds but never recorded (e.g. bought
 * before #342): the market-core TWAP as an approximate entry price, flagged
 * `approx`. With no TWAP the basis is unknown (0): take-profit and stop-loss
 * stay off for it, and nothing is persisted, so the next tick tries again.
 */
async function initialBasis(deps: TraderDeps, id: number, outcome: "Yes" | "No", shares: bigint): Promise<StoredPosition> {
  const read = deps.adapter.readMarket;
  if (read) {
    try {
      const r = await read.call(deps.adapter, BigInt(id), { useTwapSecs: deps.exit?.basisTwapSecs ?? 3_600 });
      if (r.twapBps !== undefined) {
        const twapYes = BigInt(r.twapBps);
        const price = outcome === "Yes" ? twapYes : BPS - twapYes;
        return { sharesBought: shares, collateralSpent: (shares * price) / BPS, approx: true };
      }
    } catch {
      // Too little TWAP history: fall through to an unknown basis.
    }
  }
  return { sharesBought: shares, collateralSpent: 0n, approx: true };
}

export function traderTask(deps: TraderDeps, opts: { intervalMs: number; jitterMs?: number }): Task {
  return { name: "trader", mode: deps.adapter.mode, ...opts, run: (ctx) => traderTick(deps, ctx) };
}

/**
 * A schema-v2 buy trace (#331) when the candidate carries everything v2
 * needs (pool reserves, fee, ledger, contracts); otherwise undefined and the
 * caller keeps the v1 shape. The fair value, including the estimator's full
 * `model`, is recorded so the trace replays to the same bps.
 */
export function buyTraceV2(
  deps: TraderDeps,
  c: TraderCandidate,
  order: {
    reasoning: string;
    outcome: "Yes" | "No";
    collateralIn: bigint;
    minSharesOut: bigint;
    extensions: Record<string, unknown>;
  },
) {
  const m = c.market;
  if (
    m.reserveYesStroops === undefined ||
    m.reserveNoStroops === undefined ||
    m.feeBps === undefined ||
    c.ledger === undefined ||
    c.ledgerCloseTime === undefined ||
    !deps.contracts
  )
    return undefined;
  const total = m.reserveYesStroops + m.reserveNoStroops;
  const fairValue: FairValueEstimate = c.fairValue
    ? {
        bps: c.fairValue.fairYesBps,
        source: c.fairValue.source,
        observedAt: c.fairValue.observedAt,
        ...(c.fairValue.model ? { model: c.fairValue.model } : {}),
      }
    : { bps: c.fairValueBps, source: "static", observedAt: c.ledgerCloseTime };
  return buildTraceV2({
    agent: "trader",
    marketId: String(m.marketId),
    action: "buy",
    reasoning: order.reasoning,
    inputs: {
      marketId: String(m.marketId),
      ledgerSequence: c.ledger,
      ledgerCloseTime: c.ledgerCloseTime,
      reserveYes: m.reserveYesStroops.toString(),
      reserveNo: m.reserveNoStroops.toString(),
      feeBps: m.feeBps,
      priceYesBps: total > 0n ? Number((m.reserveNoStroops * 10_000n) / total) : 0,
      fairValue,
      order: {
        outcome: order.outcome === "Yes" ? "yes" : "no",
        collateralIn: order.collateralIn.toString(),
        minSharesOut: order.minSharesOut.toString(),
      },
      contracts: deps.contracts,
      extensions: order.extensions,
    },
  });
}
