import assert from "node:assert/strict";
import test from "node:test";
import type { DueDiligenceVerdict } from "../../core/due-diligence.js";
import type { TraceStore } from "../../core/trace.js";
import type { TreasuryMode } from "../../stellar/adapter.js";
import { NoLease } from "../lease.js";
import { memoryLogger } from "../log.js";
import { Runtime } from "../runtime.js";
import { MemoryStateStore } from "../state.js";
import { TRACES, type PendingTrace } from "./traces.js";
import {
  EXITS,
  POSITIONS,
  TRADES,
  exitPolicyRejection,
  traderTask,
  type ExitState,
  type StoredPosition,
  type TraderCandidate,
  type TraderDeps,
  type TraderExitDeps,
} from "./trader.js";

const USDC = 10_000_000n;
const NOW = 1_000_000;
const approved = (marketId: string): DueDiligenceVerdict => ({
  outcome: "allow",
  reasons: [],
  commitments: "verified",
  metadata: "verified",
  resolutionPath: "verified",
  oracleTrust: "not_applicable",
  signerTrust: "not_applicable",
  marketId,
  stateFingerprint: "fixture-state",
  checkedAt: Date.now(),
});

const exit: TraderExitDeps = {
  params: {
    takeProfitBps: 3_000n,
    stopLossBps: 2_500n,
    reversalBps: 300n,
    preCloseSecs: 3_600n,
    preCloseKeepFraction: 5_000n,
    hysteresisBps: 500n,
    cooldownSecs: 1_800n,
  },
  sizing: {
    impactMarginBps: 50n,
    slippageBps: 50n,
    limitToleranceBps: 1_500n,
    minExitStroops: USDC,
  },
};

// YES at 60%.
function candidate(marketId: number, over: Partial<TraderCandidate> = {}): TraderCandidate {
  return {
    market: {
      marketId,
      question: "q",
      yesBps: 6_000,
      closeTime: NOW + 86_400,
      reserveYesStroops: 4_000n * USDC,
      reserveNoStroops: 6_000n * USDC,
      feeBps: 100,
    },
    fairValueBps: 6_000,
    uncertaintyBps: 200,
    holdings: { yes: 100n * USDC, no: 0n },
    ...over,
  };
}

interface Calls {
  order: string[];
  sells: Record<string, unknown>[];
  buys: unknown[];
}

function adapter(
  mode: "live" | "dry-run",
  calls: Calls,
  opts: { sell?: (args: Record<string, unknown>) => unknown; treasuryMode?: TreasuryMode } = {},
) {
  let traceIds = 0n;
  return {
    mode,
    agent: "GTRADER",
    quoteBuy: async () => 1_000_000n,
    agentBuyV2: async (args: unknown) => {
      calls.order.push("buy");
      calls.buys.push(args);
      return mode === "live" ? { dryRun: false as const, value: 999n } : { dryRun: true as const };
    },
    agentBuyTraced: async (args: unknown) => {
      calls.order.push("buy");
      calls.buys.push(args);
      return { dryRun: false as const, value: 999n };
    },
    publishTrace: async (args: { action: string }) => {
      calls.order.push(`publish:${String(args.action)}`);
      return { dryRun: false as const, value: 1n };
    },
    publishDecisionTrace: async () => {
      calls.order.push("publish:decision");
      return { traceId: ++traceIds };
    },
    pricePolicy: async () => ({
      maxBuyPriceBps: 9_900n,
      minSellPriceBps: 100n,
      maxImpactBps: 500n,
      maxSlippageBps: 100n,
    }),
    quoteSell: async () => 1n,
    agentSellV2: async (args: Record<string, unknown>) => {
      calls.order.push("sell");
      calls.sells.push(args);
      if (opts.sell) return opts.sell(args);
      return mode === "live"
        ? { dryRun: false as const, value: args.max_shares_in as bigint }
        : { dryRun: true as const };
    },
    ...(opts.treasuryMode ? { treasuryMode: async () => opts.treasuryMode! } : {}),
  } as unknown as TraderDeps["adapter"];
}

function deps(
  a: TraderDeps["adapter"],
  over: Partial<TraderDeps> & { now?: () => number } = {},
): TraderDeps {
  const puts: string[] = [];
  const traceStore: TraceStore = {
    put: async (hash) => {
      puts.push(hash);
      return { cid: `local://${hash}` };
    },
  };
  return {
    adapter: a,
    traceStore,
    candidates: async () => [],
    dueDiligence: async (id) => approved(id.toString()),
    minEdgeBps: 500,
    tradeSizeStroops: 100_000_000n,
    slippageBps: 50n,
    deadlineSecs: 60,
    nowSecs: over.now ?? (() => NOW),
    exit,
    ...over,
  };
}

async function tick(state: MemoryStateStore, d: TraderDeps) {
  const log = memoryLogger();
  await new Runtime({
    tasks: [traderTask(d, { intervalMs: 1 })],
    state,
    lease: new NoLease(),
    shutdownGraceMs: 1_000,
    maxConsecutiveFailures: 10,
    failureWindowMs: 1_000,
    maxFailuresInWindow: 10,
    log,
  }).runOnce();
  return log;
}

/** A recorded YES position bought at 30%: +~97% on its exit value, past take-profit. */
function seed(state: MemoryStateStore, marketId: number) {
  state.set<StoredPosition>(POSITIONS, `${marketId}:Yes`, {
    sharesBought: 100n * USDC,
    collateralSpent: 30n * USDC,
  });
}

test("sell trace recorded before agentSellV2", async () => {
  const state = new MemoryStateStore();
  seed(state, 7);
  const calls: Calls = { order: [], sells: [], buys: [] };
  let atSell: { pending: PendingTrace[]; intents: string[] } | undefined;
  const a = adapter("live", calls, {
    sell: (args) => {
      atSell = {
        pending: state.entries<PendingTrace>(TRACES).map(([, t]) => t),
        intents: state
          .entries<{ status: string }>(TRADES)
          .filter(([, v]) => v.status === "intent")
          .map(([k]) => k),
      };
      return { dryRun: false as const, value: args.max_shares_in as bigint };
    },
  });
  const d = deps(a, { heldCandidates: async () => [candidate(7)] });
  const log = await tick(state, d);
  assert.equal(calls.sells.length, 1);
  assert.deepEqual(calls.order, ["publish:sell", "sell"]);
  const sellTrace = atSell!.pending.find((t) => t.action === "sell");
  assert.ok(sellTrace, "the sell trace was queued before the sale");
  assert.equal(sellTrace.status, "published");
  assert.deepEqual(atSell!.intents, [`sell:7:${sellTrace.traceHash}`]);
  const s = calls.sells[0]!;
  assert.equal(s.market_id, 7n);
  assert.deepEqual(s.outcome, { tag: "Yes", values: undefined });
  assert.ok((s.max_shares_in as bigint) <= 100n * USDC, "never more than held");
  assert.equal(s.deadline, BigInt(NOW + 60));
  assert.ok(typeof s.limit_price_bps === "number" && s.limit_price_bps > 0);
  const decision = log.entries.find((e) => e.event === "TRADER_EXIT_DECISION")!.fields.decision as {
    reason: string;
  };
  assert.equal(decision.reason, "take_profit");
  // The basis shrinks by what was sold and the exit is stamped for the cool-down.
  const after = state.get<StoredPosition>(POSITIONS, "7:Yes")!;
  assert.equal(after.sharesBought, 100n * USDC - (s.max_shares_in as bigint));
  assert.deepEqual(state.get<ExitState>(EXITS, "7"), { lastExitAt: NOW });
  assert.equal(
    state.get<{ status: string }>(TRADES, `sell:7:${sellTrace.traceHash}`)!.status,
    "done",
  );
});

test("PriceImpactExceeded → hold, task ok", async () => {
  const state = new MemoryStateStore();
  seed(state, 8);
  const calls: Calls = { order: [], sells: [], buys: [] };
  const a = adapter("live", calls, {
    sell: () => {
      throw new Error("HostError: Error(Contract, #25)");
    },
  });
  const d = deps(a, { heldCandidates: async () => [candidate(8)] });
  const log = await tick(state, d);
  assert.ok(
    log.entries.some((e) => e.event === "TASK_OK"),
    "the task did not fail",
  );
  assert.ok(!log.entries.some((e) => e.event === "TASK_FAILED"));
  const rejected = log.entries.find((e) => e.event === "TRADER_EXIT_REJECTED")!;
  assert.equal(rejected.fields.rejection, "PriceImpactExceeded");
  assert.deepEqual(state.get<ExitState>(EXITS, "8"), { backoffUntil: NOW + 1_800 });
  // Next tick, inside the backoff: no new attempt.
  const again = await tick(state, d);
  assert.equal(calls.sells.length, 1);
  assert.ok(again.entries.some((e) => e.event === "TRADER_EXIT_BACKOFF"));
  // Any other failure still fails the task.
  const other = adapter(
    "live",
    { order: [], sells: [], buys: [] },
    {
      sell: () => {
        throw new Error("network down");
      },
    },
  );
  const s2 = new MemoryStateStore();
  seed(s2, 9);
  await assert.rejects(
    tick(s2, deps(other, { heldCandidates: async () => [candidate(9)] })),
    /network down/,
  );
});

test("policy rejections are recognised by code and name", () => {
  assert.equal(exitPolicyRejection(new Error("Error(Contract, #24)")), "PriceOutOfBand");
  assert.equal(
    exitPolicyRejection(new Error("simulation failed: SlippageExceeded")),
    "SlippageExceeded",
  );
  assert.equal(
    exitPolicyRejection(new Error("Error(Contract, #39)")),
    "MarketCoreSlippageExceeded",
  );
  assert.equal(exitPolicyRejection(new Error("Error(Contract, #2)")), undefined);
});

test("no buy after exit in same tick", async () => {
  // Fair 70% vs price 60%: the entry rule wants to buy YES, but the position
  // is past take-profit and is sold first.
  const c = candidate(11, { fairValueBps: 7_000 });
  const state = new MemoryStateStore();
  seed(state, 11);
  const calls: Calls = { order: [], sells: [], buys: [] };
  const log = await tick(
    state,
    deps(adapter("dry-run", calls), {
      candidates: async () => [c],
      heldCandidates: async () => [c],
    }),
  );
  assert.equal(calls.sells.length, 1);
  assert.deepEqual(calls.buys, []);
  assert.ok(log.entries.some((e) => e.event === "TRADER_SKIP_EXITED"));

  // Control: the same tick without the exit policy buys.
  const control: Calls = { order: [], sells: [], buys: [] };
  await tick(
    new MemoryStateStore(),
    deps(adapter("dry-run", control), { candidates: async () => [c], exit: undefined }),
  );
  assert.equal(control.sells.length, 0);
  assert.equal(control.buys.length, 1);
});

test("cool-down blocks re-entry after a confirmed exit", async () => {
  const state = new MemoryStateStore();
  seed(state, 12);
  const calls: Calls = { order: [], sells: [], buys: [] };
  let now = NOW;
  const c = candidate(12, { fairValueBps: 7_000 });
  const d = deps(adapter("live", calls), {
    now: () => now,
    candidates: async () => [{ ...c, holdings: undefined }],
    heldCandidates: async () => [c],
  });
  await tick(state, d);
  assert.equal(calls.sells.length, 1);
  // Position gone; the market still shows an edge. Inside the cool-down: no buy.
  now = NOW + 600;
  const quiet = await tick(state, { ...d, heldCandidates: async () => [] });
  assert.deepEqual(calls.buys, []);
  assert.ok(quiet.entries.some((e) => e.event === "TRADER_SKIP_EXITED"));
  // After it: the entry rule may buy again.
  now = NOW + 1_800;
  await tick(state, { ...d, heldCandidates: async () => [] });
  assert.equal(calls.buys.length, 1);
});

test("exits evaluated for near-close held markets", async () => {
  // Closes in 10 minutes: tradableMarkets would drop it, so it is only a held
  // candidate. Pre-close halves it, even under a drawdown halt.
  const c = candidate(13, { market: { ...candidate(13).market, closeTime: NOW + 600 } });
  const state = new MemoryStateStore();
  state.set<StoredPosition>(POSITIONS, "13:Yes", {
    sharesBought: 100n * USDC,
    collateralSpent: 60n * USDC,
  });
  const calls: Calls = { order: [], sells: [], buys: [] };
  const log = await tick(
    state,
    deps(adapter("live", calls, { treasuryMode: "AgentsHalted" }), {
      candidates: async () => [candidate(14, { holdings: undefined, fairValueBps: 9_000 })],
      heldCandidates: async () => [c],
    }),
  );
  assert.equal(calls.sells.length, 1);
  const decision = log.entries.find((e) => e.event === "TRADER_EXIT_DECISION")!.fields.decision as {
    reason: string;
    sharesToSell: bigint;
  };
  assert.deepEqual(decision, { kind: "exit", sharesToSell: 50n * USDC, reason: "pre_close" });
  assert.deepEqual(calls.buys, [], "AgentsHalted: no entries");
  assert.ok(log.entries.some((e) => e.event === "TRADER_SKIP_MODE"));
  assert.equal(state.get<StoredPosition>(POSITIONS, "13:Yes")!.preCloseBase, 100n * USDC);
  // Paused: sells would revert, so no exit is attempted either.
  const paused: Calls = { order: [], sells: [], buys: [] };
  await tick(
    state,
    deps(adapter("live", paused, { treasuryMode: "Paused" }), { heldCandidates: async () => [c] }),
  );
  assert.deepEqual(paused.sells, []);
});

test("own-market seed inventory without a recorded buy is left to the inventory task", async () => {
  const calls: Calls = { order: [], sells: [], buys: [] };
  const own = candidate(15, {
    creator: "CTREASURY",
    market: { ...candidate(15).market, closeTime: NOW + 600 },
  });
  const log = await tick(
    new MemoryStateStore(),
    deps(adapter("live", calls), { treasury: "CTREASURY", heldCandidates: async () => [own] }),
  );
  assert.deepEqual(calls.sells, []);
  assert.ok(
    log.entries.some(
      (e) => e.event === "TRADER_EXIT_SKIP" && e.fields.reason === "own_market_inventory",
    ),
  );
});
