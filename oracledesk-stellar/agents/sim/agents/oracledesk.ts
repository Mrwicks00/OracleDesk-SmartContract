/**
 * Our own strategies, run unmodified through the simulator:
 * `OracleDeskTrader` wraps `decideTrade` (or any function with its shape)
 * and, when given `exit`, the exit policy of core/exit.ts (#342);
 * `OracleDeskMaker` wraps `decideMarketProposal`, both acting through a
 * simulated treasury. N clones are N traders with their own treasuries and
 * the same `signalGroup`, so they see identical signals.
 */
import { BPS, calcBuy } from "../../core/fpmm.js";
import {
  basisAfterBuy,
  basisAfterSell,
  evaluateExit,
  sizeExit,
  type ExitParams,
  type ExitSizingParams,
  type PositionBasis,
  type TreasuryPricePolicy,
} from "../../core/exit.js";
import { inventoryOf } from "../../core/inventory.js";
import { decideMarketProposal, decideTrade, type MarketState, type TraderDecision } from "../../core/strategy.js";
import type { Rng } from "../rng.js";
import type { Outcome, Position } from "../market.js";
import type { AgentContext, Observation, Order, SimAgent } from "../types.js";

export type TradeStrategy = (
  market: MarketState,
  fairValueBps: number,
  opts: { minEdgeBps: number; tradeSizeStroops: bigint; maxImpactBps?: number },
) => TraderDecision;

export interface OracleDeskTraderOptions {
  signalGroup: string;
  signalNoiseBps: number;
  minEdgeBps: number;
  tradeSize: bigint;
  /** "fixed": always `tradeSize`; "edge": `tradeSize * |edge| / edgeScaleBps`, capped at `tradeSize`. */
  sizing: "fixed" | "edge";
  edgeScaleBps?: number;
  /** `min_shares_out = quote * (1 - slippage)`; null sends 0 (no protection). */
  slippageBps: number | null;
  maxImpactBps?: number;
  strategy?: TradeStrategy;
  /** Exit policy (#342); without it every position is held to resolution. */
  exit?: OracleDeskExitOptions;
}

export interface OracleDeskExitOptions {
  params: ExitParams;
  policy: TreasuryPricePolicy;
  sizing: ExitSizingParams;
  uncertaintyBps: bigint;
  voidBps?: bigint;
}

type Basis = PositionBasis & { preCloseBase?: bigint };

export class OracleDeskTrader implements SimAgent {
  /** Average-cost basis per held side, from observed fills (key `<market>:<outcome>`). */
  private readonly basis = new Map<string, Basis>();
  private readonly lastExitAt = new Map<number, bigint>();
  /** Orders sent last step, reconciled against the positions observed now. */
  private pending = new Map<number, { kind: "buy" | "sell"; outcome: Outcome; collateral: bigint; t: bigint }>();
  private lastPositions: Readonly<Record<number, Position>> = {};

  constructor(
    readonly id: string,
    readonly treasury: string,
    private readonly ctx: AgentContext,
    private readonly o: OracleDeskTraderOptions,
  ) {}

  get account(): string {
    return this.treasury;
  }

  /** Books last step's fills: a position that moved is the order that filled. */
  private reconcile(obs: Observation): void {
    for (const [id, p] of this.pending) {
      const side = p.outcome === "Yes" ? "yes" : "no";
      const delta = (obs.positions[id]?.[side] ?? 0n) - (this.lastPositions[id]?.[side] ?? 0n);
      const key = `${id}:${p.outcome}`;
      if (p.kind === "buy" && delta > 0n) {
        const b = this.basis.get(key);
        this.basis.set(key, { ...b, ...basisAfterBuy(b, delta, p.collateral) });
      } else if (p.kind === "sell" && delta < 0n) {
        const b = this.basis.get(key);
        if (b) this.basis.set(key, { ...basisAfterSell(b, -delta), ...(b.preCloseBase !== undefined ? { preCloseBase: b.preCloseBase } : {}) });
        this.lastExitAt.set(id, p.t);
      }
    }
    this.pending = new Map();
    const open = new Set(obs.markets.map((m) => m.id));
    for (const key of this.basis.keys()) if (!open.has(Number(key.split(":")[0]))) this.basis.delete(key);
  }

  /** Exit orders for held positions, before any entry (#342). */
  private exits(obs: Observation, fairOf: (id: number) => number, exited: Set<number>): Order[] {
    const x = this.o.exit!;
    const orders: Order[] = [];
    for (const m of obs.markets) {
      const pos = obs.positions[m.id];
      if (!pos) continue;
      for (const outcome of ["Yes", "No"] as const) {
        const held = outcome === "Yes" ? pos.yes : pos.no;
        const key = `${m.id}:${outcome}`;
        const b = this.basis.get(key);
        if (held <= 0n || !b || exited.has(m.id)) continue;
        const shares = b.sharesBought < held ? b.sharesBought : held;
        if (shares <= 0n) continue;
        if (b.preCloseBase === undefined && x.params.preCloseSecs > 0n && m.closeTime - obs.t <= x.params.preCloseSecs) {
          b.preCloseBase = shares;
        }
        const last = this.lastExitAt.get(m.id);
        const view = {
          outcome,
          shares,
          costBasis: (b.collateralSpent * shares) / b.sharesBought,
          pool: { reserveYes: m.reserveYes, reserveNo: m.reserveNo, feeBps: m.feeBps, setsMinted: 0n },
          fairBps: BigInt(fairOf(m.id)),
          uncertaintyBps: x.uncertaintyBps,
          ...(x.voidBps !== undefined ? { voidBps: x.voidBps } : {}),
          closeTime: m.closeTime,
          now: obs.t,
          ...(last !== undefined ? { lastExitAt: last } : {}),
          ...(b.preCloseBase !== undefined ? { preCloseBaseShares: b.preCloseBase } : {}),
        };
        const decision = evaluateExit(view, x.params);
        if (decision.kind === "hold") continue;
        const sized = sizeExit(view, decision.sharesToSell, x.policy, x.sizing);
        if (sized.kind === "hold") continue;
        exited.add(m.id);
        this.pending.set(m.id, { kind: "sell", outcome, collateral: sized.sized.collateralOut, t: obs.t });
        orders.push({
          kind: "sell",
          marketId: m.id,
          outcome,
          collateralOut: sized.sized.collateralOut,
          maxSharesIn: sized.sized.maxSharesIn,
        });
      }
    }
    return orders;
  }

  act(obs: Observation): Order[] {
    const strategy = this.o.strategy ?? decideTrade;
    const orders: Order[] = [];
    this.reconcile(obs);
    const fairs = new Map<number, number>();
    const fairOf = (id: number) => {
      let f = fairs.get(id);
      if (f === undefined) fairs.set(id, (f = this.ctx.signal(this.o.signalGroup, id, obs.t, this.o.signalNoiseBps)));
      return f;
    };
    const exited = new Set<number>();
    if (this.o.exit) orders.push(...this.exits(obs, fairOf, exited));
    const cooldown = this.o.exit?.params.cooldownSecs ?? 0n;
    for (const m of obs.markets) {
      if (exited.has(m.id)) continue;
      const last = this.lastExitAt.get(m.id);
      if (this.o.exit && last !== undefined && obs.t - last < cooldown) continue;
      const fair = fairOf(m.id);
      const state: MarketState = {
        marketId: m.id,
        question: `sim market ${m.id}`,
        yesBps: Number(m.yesBps),
        closeTime: Number(m.closeTime),
        reserveYesStroops: m.reserveYes,
        reserveNoStroops: m.reserveNo,
        feeBps: Number(m.feeBps),
      };
      const decision = strategy(state, fair, {
        minEdgeBps: this.o.minEdgeBps,
        tradeSizeStroops: this.o.tradeSize,
        maxImpactBps: this.o.maxImpactBps,
      });
      if (decision.action !== "buy" || !decision.outcome || !decision.collateralInStroops) continue;
      let size = decision.collateralInStroops;
      if (this.o.sizing === "edge") {
        const edge = BigInt(Math.abs(fair - state.yesBps));
        const scaled = (this.o.tradeSize * edge) / BigInt(this.o.edgeScaleBps ?? 2_000);
        size = scaled < size ? scaled : size;
      }
      if (size <= 0n) continue;
      const yes = decision.outcome === "Yes";
      let minSharesOut = 0n;
      if (this.o.slippageBps !== null) {
        try {
          const q = calcBuy(yes ? m.reserveYes : m.reserveNo, yes ? m.reserveNo : m.reserveYes, size, m.feeBps);
          minSharesOut = (q.sharesOut * (BPS - BigInt(this.o.slippageBps))) / BPS;
        } catch {
          continue;
        }
      }
      orders.push({
        kind: "buy",
        marketId: m.id,
        outcome: decision.outcome,
        collateralIn: size,
        minSharesOut,
        meta: { fairValueBps: fair, side: yes ? 1 : -1 },
      });
      this.pending.set(m.id, { kind: "buy", outcome: decision.outcome, collateral: size, t: obs.t });
    }
    this.lastPositions = obs.positions;
    return orders;
  }
}

export interface OracleDeskMakerOptions {
  signalGroup: string;
  signalNoiseBps: number;
  everySteps: number;
  maxMarkets: number;
  confidenceThresholdBps: number;
  seed: bigint;
  closeIn: bigint;
}
export interface OracleDeskInventoryManagerOptions {
  maxDeltaBps: number;
  targetDeltaBps?: number;
}

export class OracleDeskMaker implements SimAgent {
  private steps = 0;
  private created = 0;

  constructor(
    readonly id: string,
    readonly treasury: string,
    private readonly ctx: AgentContext,
    private readonly o: OracleDeskMakerOptions,
  ) {}

  get account(): string {
    return this.treasury;
  }

  act(obs: Observation, _rng: Rng): Order[] {
    if (this.steps++ % this.o.everySteps !== 0 || this.created >= this.o.maxMarkets) return [];
    const fair = this.ctx.nextMarketSignal(this.o.signalGroup, obs.t, this.o.signalNoiseBps);
    const decision = decideMarketProposal(
      { summary: "sim signal", proposedQuestion: `sim market @${obs.t}`, fairValueBps: fair, source: this.id, observedAt: Number(obs.t) },
      { confidenceThresholdBps: this.o.confidenceThresholdBps, defaultSeedStroops: this.o.seed },
    );
    if (decision.action !== "propose_market") return [];
    this.created++;
    return [{ kind: "create", seed: decision.seedAmountStroops!, yesBps: BigInt(decision.initialYesBps!), closeIn: this.o.closeIn }];
  }
}

/** Sells creator seed shares when the treasury becomes directionally exposed. */
export class OracleDeskInventoryManager implements SimAgent {
  constructor(readonly id: string, readonly treasury: string, private readonly o: OracleDeskInventoryManagerOptions) {}
  get account(): string { return this.treasury; }
  act(obs: Observation): Order[] {
    return obs.markets.flatMap((m) => {
      if (m.creator !== this.treasury) return [];
      const p = obs.positions[m.id];
      if (!p) return [];
      const inv = inventoryOf({ pool: { reserveYes: m.reserveYes, reserveNo: m.reserveNo, feeBps: m.feeBps }, position: p, lpOwned: true, lpFees: 0n, costBasis: 1n });
      if (inv.delta === 0n || (inv.delta < 0n ? -inv.delta : inv.delta) * 10_000n <= BigInt(this.o.maxDeltaBps) * (inv.payoutYes > inv.payoutNo ? inv.payoutYes : inv.payoutNo)) return [];
      return [{ kind: "sellShares" as const, marketId: m.id, outcome: inv.delta > 0n ? "Yes" as const : "No" as const, shares: "all" as const }];
    });
  }
}
