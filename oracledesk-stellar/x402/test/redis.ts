/**
 * #343: Redis test harness. Tests that need Redis are skipped unless
 * REDIS_URL is set (CI's node job runs a Redis service container). Every
 * harness uses its own key prefix and payment-id tag, because test files run
 * in parallel against the same database.
 */
import { randomUUID } from "node:crypto";
import { RedisStore, type RedisLike } from "../store.js";

export const REDIS_URL = process.env.REDIS_URL;
export const redisSkip: string | false = REDIS_URL ? false : "REDIS_URL not set";

export interface RedisHarness {
  store: RedisStore;
  client: RedisLike;
  /** Ledger key prefix, e.g. `x402test:<uuid>:`. */
  prefix: string;
  /** Tag to put in every payment id, so lock/fence keys are cleaned up. */
  tag: string;
  /** Simulates expiry of a payment lease as Redis sees it. */
  expireLock(paymentId: string): Promise<void>;
  close(): Promise<void>;
}

export async function openRedis(): Promise<RedisHarness> {
  if (!REDIS_URL) throw new Error("REDIS_URL not set");
  const store = await RedisStore.create(REDIS_URL);
  const client = store.client;
  const tag = `t${randomUUID().slice(0, 8)}`;
  const prefix = `x402test:${tag}:`;
  async function del(pattern: string) {
    let cursor = "0";
    do {
      const [next, keys] = (await client.call("SCAN", cursor, "MATCH", pattern, "COUNT", 500)) as [
        string,
        string[],
      ];
      cursor = next;
      if (keys.length) await client.call("DEL", ...keys);
    } while (cursor !== "0");
  }
  return {
    store,
    client,
    prefix,
    tag,
    async expireLock(paymentId) {
      // PEXPIRE 1, then wait for the key to be gone: a condition, not a sleep.
      await client.call("PEXPIRE", `lock:pay:${paymentId}`, 1);
      while (Number(await client.call("EXISTS", `lock:pay:${paymentId}`)) === 1)
        await new Promise((r) => setTimeout(r, 2));
    },
    async close() {
      await del(`${prefix}*`);
      await del(`lock:pay:*${tag}*`);
      await del(`fence:pay:*${tag}*`);
      await store.close();
    },
  };
}
