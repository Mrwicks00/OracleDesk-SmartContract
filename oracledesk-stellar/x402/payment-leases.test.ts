// #343: payment leases (renewal with the real token, lost-lease detection,
// release) over MemoryStore, and over Redis when REDIS_URL is set; plus the
// X402_STORE wiring in server.ts.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { randomUUID } from "node:crypto";
import { MemoryStore, RedisStore, type SharedStore } from "./store.js";
import { LeaseLostError, PaymentLeases, lockKey } from "./payment-leases.js";
import { MemoryPaymentLedger, SqlitePaymentLedger } from "./payment-ledger.js";
import { RedisPaymentLedger } from "./redis-payment-ledger.js";
import { buildLedger, storeKindFromEnv } from "./server.js";
import { openRedis, redisSkip, REDIS_URL } from "./test/redis.js";
import { createLogger } from "./logger.js";

const quiet = createLogger();
quiet.level = "silent";

interface Target {
  store: SharedStore;
  id(): string;
  /** Makes the store forget the lock, as if its TTL ran out. */
  expire(paymentId: string): Promise<void>;
  close(): Promise<void>;
}
const targets: { name: string; skip: string | false; open(): Promise<Target> }[] = [
  {
    name: "memory",
    skip: false,
    async open() {
      let now = 1_000_000;
      const store = new MemoryStore(() => now);
      return {
        store,
        id: () => randomUUID(),
        async expire() {
          now += 3_600_000;
        },
        async close() {},
      };
    },
  },
  {
    name: "redis",
    skip: redisSkip,
    async open() {
      const h = await openRedis();
      return {
        store: h.store,
        id: () => `${h.tag}-${randomUUID()}`,
        expire: (id) => h.expireLock(id),
        close: () => h.close(),
      };
    },
  },
];

for (const target of targets) {
  const run = (name: string, fn: (t: Target) => Promise<void>) =>
    test(`${target.name}: ${name}`, { skip: target.skip }, async () => {
      const t = await target.open();
      try {
        await fn(t);
      } finally {
        await t.close();
      }
    });

  run("one holder at a time; fences increase per acquisition", async (t) => {
    const leases = new PaymentLeases(t.store, { ttlMs: 60_000, owner: "a", logger: quiet });
    const id = t.id();
    const got = await Promise.all(Array.from({ length: 6 }, () => leases.acquire(id)));
    const held = got.filter((l) => l !== undefined);
    assert.equal(held.length, 1);
    const first = held[0]!;
    assert.equal(first.owner, "a");
    assert.equal(first.paymentId, id);
    assert.equal(await leases.isHeld(id), true);
    await leases.release(first);
    assert.equal(await leases.isHeld(id), false);
    const second = await leases.acquire(id);
    assert.ok(second && second.fence > first.fence);
    await leases.release(second);
  });

  run("renewal uses the lease's real token and extends the lock", async (t) => {
    const leases = new PaymentLeases(t.store, { ttlMs: 60_000, logger: quiet });
    const id = t.id();
    const lease = await leases.acquire(id);
    assert.ok(lease);
    // The old coordinator renewed with token "": the store refuses that.
    assert.equal(await t.store.renew({ ...lease, token: "" }, 60_000), false);
    assert.equal(await leases.renew(lease), true);
    assert.equal(lease.lost, false);
    assert.doesNotThrow(() => leases.assertHeld(lease));
    assert.equal(await leases.isHeld(id), true);
    await leases.release(lease);
  });

  run("a lease that expired and was re-acquired is detected as lost", async (t) => {
    const leases = new PaymentLeases(t.store, { ttlMs: 60_000, logger: quiet });
    const id = t.id();
    const a = await leases.acquire(id);
    assert.ok(a);
    leases.stopRenewals();
    await t.expire(id);
    const b = await leases.acquire(id);
    assert.ok(b && b.fence > a.fence);
    assert.equal(await leases.renew(a), false);
    assert.equal(a.lost, true);
    assert.throws(() => leases.assertHeld(a), LeaseLostError);
    // The stale holder's release never deletes the new holder's lock.
    await leases.release(a);
    assert.equal(await leases.isHeld(id), true);
    assert.equal(await leases.renew(b), true);
    await leases.release(b);
    assert.equal(await leases.isHeld(id), false);
  });
}

test("renewal runs every ttl/3 and flips lost on failure", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const store = new MemoryStore();
  let fail = false;
  let calls = 0;
  const renew = store.renew.bind(store);
  store.renew = async (lease, ttl) => {
    calls++;
    return fail ? false : renew(lease, ttl);
  };
  const leases = new PaymentLeases(store, { ttlMs: 300, logger: quiet });
  const lease = await leases.acquire("p");
  assert.ok(lease);
  const flush = () => new Promise((r) => setImmediate(r));
  t.mock.timers.tick(99);
  await flush();
  assert.equal(calls, 0);
  t.mock.timers.tick(1);
  await flush();
  assert.equal(calls, 1);
  assert.equal(lease.lost, false);
  fail = true;
  t.mock.timers.tick(100);
  await flush();
  assert.equal(calls, 2);
  assert.equal(lease.lost, true);
  assert.throws(() => leases.assertHeld(lease), LeaseLostError);
  // Renewal stopped with the loss.
  t.mock.timers.tick(1_000);
  await flush();
  assert.equal(calls, 2);
});

test("assertHeld fails once the local clock passes the lease's expiry", async () => {
  let now = 0;
  const leases = new PaymentLeases(new MemoryStore(), { ttlMs: 100, now: () => now, logger: quiet });
  const lease = await leases.acquire("p");
  assert.ok(lease);
  now = 99;
  assert.doesNotThrow(() => leases.assertHeld(lease));
  now = 100;
  assert.throws(() => leases.assertHeld(lease), LeaseLostError);
  assert.equal(lease.lost, true);
  leases.stopRenewals();
});

test("MemoryStore fences start above any fence a previous process issued", async () => {
  const realNow = Date.now;
  try {
    // A process that issued 999 fences for one key in its last millisecond,
    // then a restart one millisecond later.
    Date.now = () => 1_700_000_000_000;
    const old = new MemoryStore();
    let last = 0;
    for (let i = 0; i < 999; i++) {
      const l = await old.acquire("pay:x", 1);
      assert.ok(l);
      last = l.fence;
      await old.release(l);
    }
    Date.now = () => 1_700_000_000_001;
    const after = await new MemoryStore().acquire("pay:x", 1000);
    assert.ok(after && after.fence > last);
  } finally {
    Date.now = realNow;
  }
  // And a fixed base gives small, predictable fences.
  assert.equal((await new MemoryStore(undefined, { fenceBase: 0 }).acquire("k", 10))?.fence, 1);
});

test("lock key layout matches what the Redis ledger reads", () => {
  assert.equal(lockKey("abc"), "lock:pay:abc");
});

// ----- server.ts wiring -------------------------------------------------------

test("X402_STORE selects the ledger; X402_LEDGER is a deprecated alias", async () => {
  const warnings: string[] = [];
  const warn = (m: string) => warnings.push(m);
  assert.equal(storeKindFromEnv({}, warn), "sqlite");
  assert.equal(storeKindFromEnv({ X402_STORE: "memory" }, warn), "memory");
  assert.deepEqual(warnings, []);
  assert.equal(storeKindFromEnv({ X402_LEDGER: "memory" }, warn), "memory");
  assert.match(warnings.pop()!, /deprecated; use X402_STORE/);
  assert.equal(storeKindFromEnv({ X402_LEDGER: "memory", X402_STORE: "sqlite" }, warn), "sqlite");
  assert.match(warnings.pop()!, /ignored/);
  assert.throws(() => storeKindFromEnv({ X402_STORE: "postgres" }, warn), /memory, sqlite or redis/);

  const memory = await buildLedger({ X402_STORE: "memory", X402_INSTANCE_ID: "replica-7" });
  assert.ok(memory.ledger instanceof MemoryPaymentLedger);
  assert.equal(memory.leases.owner, "replica-7");
  await memory.close();

  const dir = mkdtempSync(join(tmpdir(), "x402-store-"));
  try {
    const sqlite = await buildLedger({
      X402_STORE: "sqlite",
      X402_LEDGER_PATH: join(dir, "l.sqlite"),
      X402_LOCK_TTL_MS: "5000",
    });
    assert.ok(sqlite.ledger instanceof SqlitePaymentLedger);
    assert.equal(sqlite.leases.ttlMs, 5000);
    await sqlite.close();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  await assert.rejects(buildLedger({ X402_STORE: "redis" }), /requires REDIS_URL/);
});

test("X402_STORE=redis builds the Redis ledger and leases on one connection", { skip: redisSkip }, async () => {
  const built = await buildLedger({
    X402_STORE: "redis",
    REDIS_URL,
    // CI enables AOF on its service container; allow a volatile local one.
    X402_ALLOW_VOLATILE_REDIS: "1",
  });
  const id = `wiring-${randomUUID()}`;
  try {
    assert.equal(built.kind, "redis");
    assert.ok(built.ledger instanceof RedisPaymentLedger);
    const lease = await built.leases.acquire(id);
    assert.ok(lease);
    assert.equal(await built.leases.isHeld(id), true);
    await built.leases.release(lease);
    assert.equal(await built.leases.isHeld(id), false);
  } finally {
    await (built.store as RedisStore).client.call("DEL", `fence:pay:${id}`);
    await built.close();
  }
});
