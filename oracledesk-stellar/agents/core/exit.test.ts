import assert from "node:assert/strict";
import test from "node:test";
import { BPS, calcSell, priceAfterSell, priceYesBps, sellWithinLimit } from "./fpmm.js";
import {
  basisAfterBuy,
  basisAfterSell,
  collateralForExit,
  evaluateExit,
  exitValue,
  sizeExit,
  type ExitParams,
  type ExitSizingParams,
  type PositionView,
  type TreasuryPricePolicy,
} from "./exit.js";
import { sizeSell, type PoolView } from "./sizing.js";

const USDC = 10_000_000n;
// YES at 60%: reserveNo / (reserveYes + reserveNo).
const pool: PoolView = {
  reserveYes: 4_000n * USDC,
  reserveNo: 6_000n * USDC,
  feeBps: 100n,
  setsMinted: 10_000n * USDC,
};
const params: ExitParams = {
  takeProfitBps: 2_000n,
  stopLossBps: 2_000n,
  reversalBps: 300n,
  preCloseSecs: 3_600n,
  preCloseKeepFraction: 2_500n,
  hysteresisBps: 500n,
  cooldownSecs: 600n,
};
const policy: TreasuryPricePolicy = {
  minSellPriceBps: 100n,
  maxImpactBps: 500n,
  maxSlippageBps: 100n,
};
const sizing: ExitSizingParams = {
  impactMarginBps: 50n,
  slippageBps: 50n,
  limitToleranceBps: 0n,
  minExitStroops: USDC,
  deadlineSecs: 60n,
};

function view(over: Partial<PositionView> = {}): PositionView {
  return {
    outcome: "Yes",
    shares: 100n * USDC,
    costBasis: 60n * USDC,
    pool,
    fairBps: 6_000n,
    uncertaintyBps: 200n,
    closeTime: 100_000n,
    now: 1_000n,
    ...over,
  };
}

test("take-profit triggers at threshold using exit value not mid", () => {
  const shares = 100n * USDC;
  const value = exitValue(pool, "Yes", shares)!;
  const mid = (shares * priceYesBps(pool.reserveYes, pool.reserveNo)) / BPS;
  assert.ok(value < mid, "the exit value is net of fee and slippage, below the mid mark");
  const factor = BPS + params.takeProfitBps;
  // Exactly at the threshold on the exit value: exit.
  const atThreshold = (value * BPS) / factor;
  const d = evaluateExit(view({ costBasis: atThreshold }), params);
  assert.deepEqual(d, { kind: "exit", sharesToSell: shares, reason: "take_profit" });
  // One stroop more cost is below the threshold.
  assert.equal(evaluateExit(view({ costBasis: atThreshold + 1n }), params).kind, "hold");
  // A basis that would clear the threshold on the mid mark, but not on the exit value, holds.
  const midOnly = (mid * BPS) / factor;
  assert.ok(midOnly > atThreshold);
  assert.equal(evaluateExit(view({ costBasis: midOnly }), params).kind, "hold");
});

test("stop-loss requires belief move (hysteresis)", () => {
  const shares = 100n * USDC;
  // Bought at 90%; the exit value (~59 USDC) is far below the 90 USDC cost.
  const cost = 90n * USDC;
  const entryBps = (cost * BPS) / shares;
  // Belief unchanged at the entry price: a price drop alone never stops out.
  assert.deepEqual(evaluateExit(view({ costBasis: cost, fairBps: entryBps }), params), {
    kind: "hold",
    reason: "no_trigger",
  });
  // Belief moved, but only by exactly the hysteresis band: still held.
  assert.equal(
    evaluateExit(view({ costBasis: cost, fairBps: entryBps - params.hysteresisBps }), params).kind,
    "hold",
  );
  // Belief moved past the band: stop out of the whole position.
  assert.deepEqual(
    evaluateExit(view({ costBasis: cost, fairBps: entryBps - params.hysteresisBps - 1n }), params),
    { kind: "exit", sharesToSell: shares, reason: "stop_loss" },
  );
  // A loss smaller than the stop never fires, whatever the belief.
  assert.equal(evaluateExit(view({ costBasis: 61n * USDC, fairBps: 6_000n }), params).kind, "hold");
});

test("edge reversal sizes via sizeSell", () => {
  // Held YES trades at 60% while fair is 45% ± 2%: well past the 3% band.
  const p = view({ fairBps: 4_500n, costBasis: 0n });
  const d = evaluateExit(p, params);
  const expected = sizeSell(
    pool,
    "Yes",
    { yes: p.shares, no: 0n },
    { fairYesBps: 4_500n, uncertaintyBps: 200n },
    {
      kellyFractionNumerator: 1n,
      kellyFractionDenominator: 1n,
      bufferBps: 0n,
      slippageBps: 0n,
      minTradeStroops: 0n,
    },
  )!;
  assert.deepEqual(d, {
    kind: "exit",
    sharesToSell: expected.expectedSharesIn,
    reason: "edge_reversal",
  });
  // Inside the band (fair + uncertainty within reversalBps of price): hold.
  assert.equal(evaluateExit(view({ fairBps: 5_600n, costBasis: 0n }), params).kind, "hold");
  // The void probability widens the uncertainty and can hold a reversal back.
  assert.equal(evaluateExit(view({ fairBps: 5_400n, costBasis: 0n }), params).kind, "exit");
  assert.equal(
    evaluateExit(view({ fairBps: 5_400n, costBasis: 0n, voidBps: 300n }), params).kind,
    "hold",
  );
});

test("pre-close reduces to keep fraction", () => {
  const shares = 100n * USDC;
  const closeTime = 10_000n;
  assert.equal(
    evaluateExit(view({ closeTime, now: closeTime - 3_601n, costBasis: 0n }), params).kind,
    "hold",
  );
  const d = evaluateExit(view({ closeTime, now: closeTime - 3_600n, costBasis: 0n }), params);
  assert.deepEqual(d, { kind: "exit", sharesToSell: shares - shares / 4n, reason: "pre_close" });
  // Part of it sold already (impact clamp): the keep target is taken from the base.
  const partial = evaluateExit(
    view({
      closeTime,
      now: closeTime - 100n,
      costBasis: 0n,
      shares: 60n * USDC,
      preCloseBaseShares: shares,
    }),
    params,
  );
  assert.deepEqual(partial, { kind: "exit", sharesToSell: 35n * USDC, reason: "pre_close" });
  assert.equal(
    evaluateExit(
      view({
        closeTime,
        now: closeTime - 100n,
        costBasis: 0n,
        shares: 25n * USDC,
        preCloseBaseShares: shares,
      }),
      params,
    ).kind,
    "hold",
  );
  assert.deepEqual(evaluateExit(view({ closeTime, now: closeTime }), params), {
    kind: "hold",
    reason: "market_closed",
  });
});

test("impact clamp produces partial exit", () => {
  const p = view({ shares: 2_000n * USDC, fairBps: 2_000n, costBasis: 0n });
  const r = sizeExit(p, p.shares, policy, sizing);
  assert.equal(r.kind, "sell");
  if (r.kind !== "sell") return;
  const s = r.sized;
  assert.ok(s.clamped);
  assert.ok(s.sharesIn < p.shares);
  const yesBefore = priceYesBps(pool.reserveYes, pool.reserveNo);
  const q = calcSell(pool.reserveYes, pool.reserveNo, s.collateralOut, pool.feeBps);
  assert.equal(q.sharesIn, s.sharesIn);
  const moved = yesBefore - priceAfterSell(true, q);
  assert.ok(moved <= policy.maxImpactBps - sizing.impactMarginBps, `moved ${moved}`);
  // The next stroop of shares would break the budget.
  const next = collateralForExit(pool, "Yes", s.sharesIn + 2n)!;
  assert.ok(yesBefore - priceAfterSell(true, next.quote) >= moved);
  assert.ok(sellWithinLimit(s.collateralOut, s.sharesIn, s.limitPriceBps));
  assert.equal(s.deadline, p.now + sizing.deadlineSecs);
  // A budget that leaves less than the minimum holds as impact_limited.
  assert.deepEqual(sizeExit(p, p.shares, { ...policy, maxImpactBps: 50n }, sizing), {
    kind: "hold",
    reason: "impact_limited",
  });
  // The treasury's sell floor.
  assert.deepEqual(sizeExit(p, p.shares, { ...policy, minSellPriceBps: 6_001n }, sizing), {
    kind: "hold",
    reason: "price_out_of_band",
  });
  // Fair far above the price: selling would land below the fair-value floor.
  assert.deepEqual(sizeExit(view({ fairBps: 9_000n }), 10n * USDC, policy, sizing), {
    kind: "hold",
    reason: "below_fair_floor",
  });
});

test("never sells more than held", () => {
  const generous: TreasuryPricePolicy = {
    minSellPriceBps: 0n,
    maxImpactBps: BPS,
    maxSlippageBps: BPS,
  };
  for (const shares of [1n * USDC, 37n * USDC, 500n * USDC, 5_000n * USDC]) {
    for (const fairBps of [500n, 3_000n, 6_000n]) {
      for (const outcome of ["Yes", "No"] as const) {
        const p = view({ shares, fairBps, outcome, costBasis: 0n, closeTime: 2_000n });
        const d = evaluateExit(p, { ...params, preCloseKeepFraction: 0n });
        assert.equal(d.kind, "exit");
        if (d.kind !== "exit") continue;
        assert.ok(d.sharesToSell <= shares);
        const r = sizeExit(p, shares * 10n, generous, {
          ...sizing,
          slippageBps: BPS,
          minExitStroops: 0n,
        });
        if (r.kind !== "sell") continue;
        assert.ok(r.sized.sharesIn <= shares, "expected shares in");
        assert.ok(r.sized.maxSharesIn <= shares, "max_shares_in");
        const [sold, other] =
          outcome === "Yes" ? [pool.reserveYes, pool.reserveNo] : [pool.reserveNo, pool.reserveYes];
        assert.ok(calcSell(sold, other, r.sized.collateralOut, pool.feeBps).sharesIn <= shares);
      }
    }
  }
});

test("cooldown suppresses repeated exits", () => {
  const value = exitValue(pool, "Yes", 100n * USDC)!;
  const profitable = view({ costBasis: value / 2n });
  assert.equal(evaluateExit(profitable, params).kind, "exit");
  assert.deepEqual(evaluateExit({ ...profitable, lastExitAt: profitable.now - 10n }, params), {
    kind: "hold",
    reason: "cooldown",
  });
  assert.equal(
    evaluateExit({ ...profitable, lastExitAt: profitable.now - params.cooldownSecs }, params).kind,
    "exit",
  );
  // Pre-close is clock-driven and is not held by the cool-down.
  const closing = view({
    costBasis: 0n,
    closeTime: profitable.now + 60n,
    lastExitAt: profitable.now - 10n,
  });
  assert.equal(evaluateExit(closing, params).kind, "exit");
});

test("cost basis follows fills at average cost", () => {
  let b = basisAfterBuy(undefined, 100n, 60n);
  b = basisAfterBuy(b, 100n, 40n);
  assert.deepEqual(b, { sharesBought: 200n, collateralSpent: 100n });
  assert.deepEqual(basisAfterSell(b, 50n), { sharesBought: 150n, collateralSpent: 75n });
  assert.deepEqual(basisAfterSell({ ...b, approx: true }, 500n), {
    sharesBought: 0n,
    collateralSpent: 0n,
    approx: true,
  });
});

test("invalid inputs are rejected", () => {
  assert.throws(() => evaluateExit(view({ fairBps: 10_001n }), params), RangeError);
  assert.throws(
    () => evaluateExit(view(), { ...params, preCloseKeepFraction: 10_001n }),
    RangeError,
  );
  assert.deepEqual(evaluateExit(view({ shares: 0n }), params), {
    kind: "hold",
    reason: "no_position",
  });
});

test("a position the pool cannot mark still de-risks before close", () => {
  // One share is below the curve's resolution on an even pool: no exit
  // value, so the PnL rules are off, but the pre-close rule runs on the clock.
  const even: PoolView = { ...pool, reserveYes: 5_000n * USDC, reserveNo: 5_000n * USDC };
  assert.equal(exitValue(even, "Yes", 1n), undefined);
  const dust = view({ pool: even, shares: 1n, costBasis: 1_000n, closeTime: 1_060n });
  assert.deepEqual(evaluateExit(dust, { ...params, preCloseKeepFraction: 0n }), {
    kind: "exit",
    sharesToSell: 1n,
    reason: "pre_close",
  });
  assert.deepEqual(evaluateExit({ ...dust, closeTime: 100_000n }, params), {
    kind: "hold",
    reason: "no_trigger",
  });
});
