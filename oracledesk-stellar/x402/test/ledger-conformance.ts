/**
 * #343: the fencing rules every PaymentLedger implements (memory, SQLite,
 * Redis). Each case gets its own payment ids, so one ledger can be shared.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import {
  LedgerConflict,
  type PaymentClaim,
  type PaymentLedger,
} from "../payment-ledger.js";
import type { PaymentLeases } from "../payment-leases.js";

export function claimFor(paymentId: string, extra: Partial<PaymentClaim> = {}): PaymentClaim {
  return {
    paymentId,
    traceId: "1",
    traceHash: "h",
    network: "stellar:testnet",
    payTo: "G",
    amount: "100",
    asset: "C",
    expiresAt: Date.now() + 60_000,
    ...extra,
  };
}

export interface ConformanceTarget {
  name: string;
  skip?: string | false;
  /** A fresh (or isolated) ledger and leases sharing one store. */
  open(): Promise<{
    ledger: PaymentLedger;
    leases: PaymentLeases;
    /** Prefix for payment ids, so a shared store can be cleaned up. */
    idPrefix?: string;
    close(): Promise<void>;
  }>;
}

export function fencedLedgerConformance(target: ConformanceTarget) {
  let idPrefix = "conf-";
  const run = (name: string, fn: (l: PaymentLedger, leases: PaymentLeases) => Promise<void>) =>
    test(`${target.name}: ${name}`, { skip: target.skip }, async () => {
      const t = await target.open();
      idPrefix = t.idPrefix ?? "conf-";
      try {
        await fn(t.ledger, t.leases);
      } finally {
        await t.close();
      }
    });
  const id = () => `${idPrefix}${randomUUID()}`;

  run("claim stores fence and owner; a second claim returns the row unchanged", async (l) => {
    const p = id();
    const first = await l.claim(claimFor(p, { owner: "a" }), 1);
    assert.equal(first.created, true);
    assert.equal(first.entry.state, "verifying");
    assert.equal(first.entry.fence, 1);
    assert.equal(first.entry.owner, "a");
    const second = await l.claim(claimFor(p, { owner: "b", traceId: "other" }), 1);
    assert.equal(second.created, false);
    assert.equal(second.entry.owner, "a");
    assert.equal(second.entry.traceId, "1");
  });

  run("equal fence moves the row; a lower fence is refused and changes nothing", async (l) => {
    const p = id();
    await l.claim(claimFor(p), 1);
    await l.transition(p, ["verifying"], "verifying", {}, { fence: 2, owner: "a" });
    const settling = await l.transition(p, ["verifying"], "settling", { settleStartedAt: 123 }, { fence: 2, owner: "a" });
    assert.equal(settling.state, "settling");
    assert.equal(settling.settleStartedAt, 123);
    await assert.rejects(
      l.transition(p, ["settling"], "settled", { settlementTx: "x" }, { fence: 1, owner: "stale" }),
      LedgerConflict,
    );
    const after = await l.get(p);
    assert.equal(after?.state, "settling");
    assert.equal(after?.settlementTx, undefined);
    assert.equal(after?.fence, 2);
    assert.equal(after?.owner, "a");
    assert.equal((await l.transition(p, ["settling"], "settled", {}, { fence: 2 })).state, "settled");
    assert.equal((await l.transition(p, ["settled"], "delivered", {}, { fence: 2 })).state, "delivered");
  });

  run("takeover from verifying with a higher fence; the old owner then conflicts", async (l) => {
    const p = id();
    await l.claim(claimFor(p, { owner: "a" }), 1);
    const taken = await l.transition(p, ["verifying"], "verifying", {}, { fence: 2, owner: "b" });
    assert.equal(taken.fence, 2);
    assert.equal(taken.owner, "b");
    await assert.rejects(l.transition(p, ["verifying"], "settling", {}, { fence: 1, owner: "a" }), LedgerConflict);
    await assert.rejects(l.transition(p, ["verifying"], "failed", {}, { fence: 1, owner: "a" }), LedgerConflict);
    assert.equal((await l.get(p))?.state, "verifying");
    assert.equal((await l.transition(p, ["verifying"], "settling", {}, { fence: 2 })).state, "settling");
  });

  run("a settling row is never taken back to settled, only to indeterminate", async (l) => {
    const p = id();
    await l.claim(claimFor(p), 1);
    await l.transition(p, ["verifying"], "settling", {}, { fence: 1 });
    await assert.rejects(l.transition(p, ["settling"], "settled", {}, { fence: 2 }), LedgerConflict);
    await assert.rejects(l.transition(p, ["settling"], "failed", {}, { fence: 2 }), LedgerConflict);
    const ind = await l.transition(p, ["settling"], "indeterminate", { error: "lease expired" }, { fence: 2, owner: "b" });
    assert.equal(ind.state, "indeterminate");
    assert.equal(ind.fence, 2);
    // The old owner's settle result can no longer land, nor be delivered.
    await assert.rejects(l.transition(p, ["settling"], "settled", {}, { fence: 1 }), LedgerConflict);
    await assert.rejects(
      l.transition(p, ["indeterminate"], "delivered", {}, { fence: 1 }),
      LedgerConflict,
    );
  });

  run("no takeover of settled rows; unfenced transitions (replay, refunds) still apply", async (l) => {
    const p = id();
    await l.claim(claimFor(p), 1);
    await l.transition(p, ["verifying"], "settling", {}, { fence: 1 });
    await l.transition(p, ["settling"], "settled", { responseBody: '{"a":1}' }, { fence: 1 });
    await assert.rejects(l.transition(p, ["settled"], "delivered", {}, { fence: 2 }), LedgerConflict);
    const delivered = await l.transition(p, ["settled", "delivered"], "delivered");
    assert.equal(delivered.state, "delivered");
    assert.equal(delivered.fence, 1);
    assert.equal(delivered.responseBody, '{"a":1}');
  });

  run("reconcileStuck skips rows whose lease is held", async (l, leases) => {
    const held = id();
    const free = id();
    const lease = await leases.acquire(held);
    assert.ok(lease);
    try {
      await l.claim(claimFor(held), lease.fence);
      await l.transition(held, ["verifying"], "settling", {}, { fence: lease.fence });
      const other = await leases.acquire(free);
      assert.ok(other);
      await l.claim(claimFor(free), other.fence);
      await leases.release(other);
      assert.equal(await l.reconcileStuck(0, { isLeaseHeld: (x) => leases.isHeld(x) }), 1);
      assert.equal((await l.get(held))?.state, "settling");
      assert.equal((await l.get(free))?.state, "indeterminate");
    } finally {
      await leases.release(lease);
    }
    // Once released (or expired), the row is abandoned and reconciled.
    assert.equal(await l.reconcileStuck(0, { isLeaseHeld: (x) => leases.isHeld(x) }), 1);
    assert.equal((await l.get(held))?.state, "indeterminate");
  });
}
