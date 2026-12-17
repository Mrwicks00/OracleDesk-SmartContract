// #343: RedisPaymentLedger against a real Redis. Skipped unless REDIS_URL is
// set (CI runs a Redis service container for this job).
import { test } from "node:test";
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { LedgerConflict } from "./payment-ledger.js";
import { PaymentLeases } from "./payment-leases.js";
import {
  assertRedisDurable,
  LedgerRecordTooLarge,
  RedisPaymentLedger,
} from "./redis-payment-ledger.js";
import { claimFor, fencedLedgerConformance } from "./test/ledger-conformance.js";
import { openRedis, redisSkip, type RedisHarness } from "./test/redis.js";
import { createLogger } from "./logger.js";

const quiet = createLogger();
quiet.level = "silent";

fencedLedgerConformance({
  name: "redis",
  skip: redisSkip,
  async open() {
    const h = await openRedis();
    const ledger = new RedisPaymentLedger(h.client, { prefix: h.prefix });
    const leases = new PaymentLeases(h.store, { owner: "test", logger: quiet });
    return {
      ledger,
      leases,
      idPrefix: `${h.tag}-`,
      async close() {
        leases.stopRenewals();
        await h.close();
      },
    };
  },
});

async function withLedger(
  fn: (l: RedisPaymentLedger, h: RedisHarness, id: () => string) => Promise<void>,
  opts: ConstructorParameters<typeof RedisPaymentLedger>[1] = {},
) {
  const h = await openRedis();
  try {
    await fn(new RedisPaymentLedger(h.client, { prefix: h.prefix, ...opts }), h, () => `${h.tag}-${randomUUID()}`);
  } finally {
    await h.close();
  }
}

test("redis: fields round-trip; responseBody is base64 at rest; active set tracks live rows", { skip: redisSkip }, () =>
  withLedger(async (l, h, id) => {
    const p = id();
    const body = JSON.stringify({ traceId: "1", content: { "ü": "bytes \u0000 kept" } });
    const { created, entry } = await l.claim(
      claimFor(p, {
        responseBody: body,
        traceBytes: Buffer.from("trace").toString("base64"),
        maxLedger: 77,
        auths: [{ address: "G1", nonce: "5", expirationLedger: 9 }],
        owner: "r1",
      }),
      1,
    );
    assert.equal(created, true);
    assert.equal(entry.responseBody, body);
    assert.deepEqual(entry.auths, [{ address: "G1", nonce: "5", expirationLedger: 9 }]);
    assert.equal(entry.maxLedger, 77);
    assert.equal(typeof entry.createdAt, "number");
    const raw = (await h.client.call("HGET", `${h.prefix}pay:${p}`, "responseBody")) as string;
    assert.equal(raw, Buffer.from(body).toString("base64"));
    assert.equal(Number(await h.client.call("ZSCORE", `${h.prefix}pay:active`, p)), entry.updatedAt);
    const settled = await l.transition(p, ["verifying"], "settling", {}, { fence: 1 }).then(() =>
      l.transition(p, ["settling"], "settled", { receiptBackfilled: true, settledAt: 5, paymentId: "x" } as never, { fence: 1 }),
    );
    assert.equal(settled.receiptBackfilled, true);
    assert.equal(settled.settledAt, 5);
    assert.equal(settled.paymentId, p, "identity is immutable");
    assert.equal(await h.client.call("ZSCORE", `${h.prefix}pay:active`, p), null);
    assert.deepEqual(await l.get(p), settled);
    assert.equal(await l.get(id()), undefined);
  }),
);

test("redis: concurrent claims create one row; concurrent CAS has one winner", { skip: redisSkip }, () =>
  withLedger(async (l, _h, id) => {
    const p = id();
    const claims = await Promise.all(Array.from({ length: 8 }, () => l.claim(claimFor(p), 1)));
    assert.equal(claims.filter((c) => c.created).length, 1);
    const cas = await Promise.allSettled(
      Array.from({ length: 8 }, () => l.transition(p, ["verifying"], "settling", {}, { fence: 1 })),
    );
    assert.equal(cas.filter((r) => r.status === "fulfilled").length, 1);
    for (const r of cas)
      if (r.status === "rejected") assert.ok(r.reason instanceof LedgerConflict);
  }),
);

test("redis: terminal rows expire after retention; the fence key outlives the row", { skip: redisSkip }, () =>
  withLedger(
    async (l, h, id) => {
      const p = id();
      // A real fence key, as PaymentLeases creates it.
      await h.client.call("INCR", `fence:pay:${p}`);
      await l.claim(claimFor(p), 1);
      await l.transition(p, ["verifying"], "settling", {}, { fence: 1 });
      await l.transition(p, ["settling"], "settled", {}, { fence: 1 });
      assert.equal(Number(await h.client.call("PTTL", `${h.prefix}pay:${p}`)), -1, "settled is not terminal");
      await l.transition(p, ["settled"], "delivered", {}, { fence: 1 });
      const rowTtl = Number(await h.client.call("PTTL", `${h.prefix}pay:${p}`));
      const fenceTtl = Number(await h.client.call("PTTL", `fence:pay:${p}`));
      assert.ok(rowTtl > 0 && rowTtl <= 3_600_000, `row ttl ${rowTtl}`);
      assert.ok(fenceTtl > rowTtl + 86_000_000, `fence ttl ${fenceTtl}`);
      // Leaving a terminal state (a later refund) makes the row durable again.
      await l.transition(p, ["delivered"], "refund_pending");
      assert.equal(Number(await h.client.call("PTTL", `${h.prefix}pay:${p}`)), -1);
      assert.equal(Number(await h.client.call("PTTL", `fence:pay:${p}`)), -1);
    },
    { retentionMs: 3_600_000 },
  ),
);

test("redis: a missing row for a previously leased payment is indeterminate, never new", { skip: redisSkip }, () =>
  withLedger(async (l, _h, id) => {
    const p = id();
    const { created, entry } = await l.claim(claimFor(p), 2);
    assert.equal(created, false);
    assert.equal(entry.state, "indeterminate");
    assert.match(entry.error ?? "", /data loss/);
    await assert.rejects(l.transition(p, ["verifying"], "settling", {}, { fence: 2 }), LedgerConflict);
  }),
);

test("redis: oversized records are refused before anything is written", { skip: redisSkip }, () =>
  withLedger(
    async (l, _h, id) => {
      const p = id();
      await assert.rejects(l.claim(claimFor(p, { responseBody: "x".repeat(65) }), 1), LedgerRecordTooLarge);
      await assert.rejects(
        l.claim(claimFor(p, { traceBytes: Buffer.alloc(65).toString("base64") }), 1),
        LedgerRecordTooLarge,
      );
      assert.equal(await l.get(p), undefined);
      await l.claim(claimFor(p, { responseBody: "x".repeat(64) }), 1);
      await assert.rejects(
        l.transition(p, ["verifying"], "failed", { responseBody: "y".repeat(65) }),
        LedgerRecordTooLarge,
      );
      assert.equal((await l.get(p))?.state, "verifying");
    },
    { maxRecordBytes: 64 },
  ),
);

test("redis: reconcileStuck checks the lock atomically and respects age", { skip: redisSkip }, () =>
  withLedger(async (l, h, id) => {
    const leases = new PaymentLeases(h.store, { owner: "r1", logger: quiet });
    const held = id();
    const abandoned = id();
    const lease = await leases.acquire(held);
    const gone = await leases.acquire(abandoned);
    assert.ok(lease && gone);
    await l.claim(claimFor(held), lease.fence);
    await l.claim(claimFor(abandoned), gone.fence);
    await l.transition(abandoned, ["verifying"], "settling", {}, { fence: gone.fence });
    // Too young: nothing is touched, held or not.
    assert.equal(await l.reconcileStuck(3_600_000), 0);
    leases.stopRenewals();
    await h.expireLock(abandoned);
    assert.equal(await l.reconcileStuck(0), 1);
    assert.equal((await l.get(held))?.state, "verifying");
    const ind = await l.get(abandoned);
    assert.equal(ind?.state, "indeterminate");
    assert.deepEqual(await l.listByState(["indeterminate"], 0, 10).then((r) => r.map((e) => e.paymentId)), [abandoned]);
    await leases.release(lease);
  }),
);

test("redis: listByState and countByState; expired terminal rows drop out", { skip: redisSkip }, () =>
  withLedger(
    async (l, h, id) => {
      const [a, b, c] = [id(), id(), id()];
      for (const p of [a, b, c]) await l.claim(claimFor(p), 1);
      await l.transition(c, ["verifying"], "failed", {}, { fence: 1 });
      assert.deepEqual(await l.countByState(), { verifying: 2, failed: 1 });
      const listed = await l.listByState(["verifying", "failed"], 0, 10);
      assert.deepEqual(new Set(listed.map((e) => e.paymentId)), new Set([a, b, c]));
      assert.equal((await l.listByState(["verifying"], 3_600_000, 10)).length, 0);
      assert.equal((await l.listByState(["verifying", "failed"], 0, 2)).length, 2);
      // The failed row's retention is 50 ms: wait until Redis expired it.
      while (Number(await h.client.call("EXISTS", `${h.prefix}pay:${c}`)) === 1)
        await new Promise((r) => setTimeout(r, 5));
      assert.deepEqual(await l.countByState(), { verifying: 2 });
      assert.deepEqual((await l.listByState(["failed"], 0, 10)).length, 0);
    },
    { retentionMs: 50 },
  ),
);

test("redis: refund records are unique per payment, summed and paged", { skip: redisSkip }, () =>
  withLedger(async (l, _h, id) => {
    const [a, b] = [id(), id()];
    const rec = (paymentId: string, amount: string, createdAt: number) => ({
      refundId: `r-${paymentId}`,
      paymentId,
      state: "pending" as const,
      amount,
      asset: "C",
      payer: "G",
      createdAt,
      updatedAt: createdAt,
    });
    assert.equal(await l.refunds.insert(rec(a, "5", 10)), true);
    assert.equal(await l.refunds.insert(rec(a, "5", 11)), false);
    assert.equal(await l.refunds.insert(rec(b, "7", 20)), true);
    assert.deepEqual(await l.refunds.get(a), rec(a, "5", 10));
    assert.equal(await l.refunds.sumSince(9), 12n);
    assert.equal(await l.refunds.sumSince(15), 7n);
    const upd = await l.refunds.update(b, { state: "rejected", txHash: "h" });
    assert.equal(upd.state, "rejected");
    assert.equal(upd.txHash, "h");
    assert.equal(await l.refunds.sumSince(9), 5n);
    const p1 = await l.refunds.list(undefined, 0, 1);
    assert.deepEqual(p1.items.map((r) => r.paymentId), [a]);
    assert.equal(p1.next, 1);
    assert.deepEqual((await l.refunds.list("rejected", 0, 10)).items.map((r) => r.paymentId), [b]);
    await assert.rejects(l.refunds.update(id(), { state: "failed" }), LedgerConflict);
  }),
);

test("redis: durability check accepts AOF and refuses a volatile server", { skip: redisSkip }, async () => {
  const h = await openRedis();
  try {
    const info = String(await h.client.call("INFO", "persistence"));
    const aof = /^aof_enabled:1\r?$/m.test(info);
    if (aof) assert.equal((await assertRedisDurable(h.client, false)).aof, true);
    else await assert.rejects(assertRedisDurable(h.client, false), /appendonly yes/);
    // A fake volatile server is refused unless explicitly allowed.
    const volatile = {
      ...h.client,
      call: async (cmd: string) => (cmd === "INFO" ? "# Persistence\r\naof_enabled:0\r\n" : ["appendfsync", "no"]),
    } as typeof h.client;
    await assert.rejects(assertRedisDurable(volatile, false), /appendonly yes/);
    assert.equal((await assertRedisDurable(volatile, true)).aof, false);
  } finally {
    await h.close();
  }
});
