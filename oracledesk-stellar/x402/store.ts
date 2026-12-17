/**
 * SharedStore: distributed KV + lock primitive for multi-instance x402.
 * MemoryStore for single-instance, RedisStore for multi-instance deployment.
 *
 * Lease keys (#343): `acquire(key)` holds `lock:{key}` (value = random token,
 * PX = ttl) and increments `fence:{key}`. Payment leases use `key = pay:{id}`;
 * the Redis payment ledger reads `lock:pay:{id}` to tell live rows from
 * abandoned ones and gives `fence:pay:{id}` the same lifetime as the row.
 */
import { randomUUID } from "node:crypto";

export interface Lease {
  key: string;
  token: string;
  fence: number;
  expiresAt: number;
}

export interface SharedStore {
  get(key: string): Promise<string | undefined>;
  set(key: string, value: string, opts?: { ttlMs?: number; nx?: boolean }): Promise<boolean>;
  cas(key: string, expected: string | undefined, next: string, ttlMs?: number): Promise<boolean>;
  incr(key: string, by: number, ttlMs: number): Promise<number>;
  acquire(key: string, ttlMs: number): Promise<Lease | undefined>;
  renew(lease: Lease, ttlMs: number): Promise<boolean>;
  release(lease: Lease): Promise<boolean>;
  close(): Promise<void>;
}

interface MemEntry {
  value: string;
  expiresAt?: number;
}

export class MemoryStore implements SharedStore {
  private readonly kv = new Map<string, MemEntry>();
  private readonly fences = new Map<string, number>();
  private clock: () => number;
  /**
   * Fences start at `fenceBase + 1`. The default seeds it from the wall clock
   * (microseconds), so a single-instance SQLite deployment that restarts keeps
   * issuing fences above those it persisted before the restart.
   */
  private readonly fenceBase: number;

  constructor(clock?: () => number, opts: { fenceBase?: number } = {}) {
    this.clock = clock ?? (() => Date.now());
    this.fenceBase = opts.fenceBase ?? Date.now() * 1000;
  }

  private live(entry: MemEntry | undefined): string | undefined {
    if (!entry) return undefined;
    if (entry.expiresAt !== undefined && this.clock() >= entry.expiresAt) return undefined;
    return entry.value;
  }

  async get(key: string): Promise<string | undefined> {
    return this.live(this.kv.get(key));
  }

  async set(key: string, value: string, opts?: { ttlMs?: number; nx?: boolean }): Promise<boolean> {
    if (opts?.nx && this.live(this.kv.get(key)) !== undefined) return false;
    const expiresAt = opts?.ttlMs !== undefined ? this.clock() + opts.ttlMs : undefined;
    this.kv.set(key, { value, expiresAt });
    return true;
  }

  async cas(key: string, expected: string | undefined, next: string, ttlMs?: number): Promise<boolean> {
    const current = this.live(this.kv.get(key));
    if (current !== expected) return false;
    const expiresAt = ttlMs !== undefined ? this.clock() + ttlMs : undefined;
    this.kv.set(key, { value: next, expiresAt });
    return true;
  }

  async incr(key: string, by: number, ttlMs: number): Promise<number> {
    const current = this.live(this.kv.get(key));
    const val = (current !== undefined ? Number(current) : 0) + by;
    const expiresAt = current === undefined ? this.clock() + ttlMs : this.kv.get(key)!.expiresAt;
    this.kv.set(key, { value: String(val), expiresAt });
    return val;
  }

  async acquire(key: string, ttlMs: number): Promise<Lease | undefined> {
    const lockKey = `lock:${key}`;
    const token = randomUUID();
    const ok = await this.set(lockKey, token, { ttlMs, nx: true });
    if (!ok) return undefined;
    const fence = (this.fences.get(key) ?? this.fenceBase) + 1;
    this.fences.set(key, fence);
    return { key, token, fence, expiresAt: this.clock() + ttlMs };
  }

  async renew(lease: Lease, ttlMs: number): Promise<boolean> {
    const lockKey = `lock:${lease.key}`;
    const current = this.live(this.kv.get(lockKey));
    if (current !== lease.token) return false;
    this.kv.set(lockKey, { value: lease.token, expiresAt: this.clock() + ttlMs });
    lease.expiresAt = this.clock() + ttlMs;
    return true;
  }

  async release(lease: Lease): Promise<boolean> {
    const lockKey = `lock:${lease.key}`;
    const current = this.live(this.kv.get(lockKey));
    if (current !== lease.token) return false;
    this.kv.delete(lockKey);
    return true;
  }

  async close(): Promise<void> {
    this.kv.clear();
  }
}

/** The subset of an ioredis client the x402 store and ledger use. */
export interface RedisLike {
  connect(): Promise<void>;
  get(key: string): Promise<string | null>;
  set(key: string, value: string, ...args: (string | number)[]): Promise<"OK" | number | null>;
  eval(script: string, numKeys: number, ...args: (string | number)[]): Promise<unknown>;
  call(command: string, ...args: (string | number)[]): Promise<unknown>;
  quit(): Promise<unknown>;
}

interface RedisModule {
  default: new (url: string, options: {
    maxRetriesPerRequest: number;
    enableOfflineQueue: boolean;
    lazyConnect: boolean;
  }) => RedisLike;
}

export class StoreUnavailableError extends Error {
  override name = "StoreUnavailableError";
}

/**
 * RedisStore using ioredis. Uses Lua scripts for atomic CAS, release and renew.
 * Requires REDIS_URL env var. Fails fast on connection errors (no silent fallback).
 */
export class RedisStore implements SharedStore {
  private constructor(private readonly redis: RedisLike) {}

  /** The connection, shared with `RedisPaymentLedger`. */
  get client(): RedisLike {
    return this.redis;
  }

  static async create(redisUrl: string): Promise<RedisStore> {
    // A variable specifier keeps ioredis (an optional dependency) out of the
    // static import graph: it is loaded only when X402_STORE=redis.
    const moduleName = "ioredis";
    let Redis: RedisModule["default"];
    try {
      ({ default: Redis } = await import(moduleName) as RedisModule);
    } catch (error) {
      throw new StoreUnavailableError(
        "X402_STORE=redis requires the optional dependency ioredis, which is not installed " +
          "(install it with `npm install ioredis`, or do not omit optional dependencies)",
        { cause: error },
      );
    }
    const redis = new Redis(redisUrl, {
      maxRetriesPerRequest: 1,
      enableOfflineQueue: false,
      lazyConnect: true,
    });
    await redis.connect();
    return new RedisStore(redis);
  }

  async get(key: string): Promise<string | undefined> {
    const val = await this.redis.get(key);
    return val ?? undefined;
  }

  async set(key: string, value: string, opts?: { ttlMs?: number; nx?: boolean }): Promise<boolean> {
    const args: (string | number)[] = [];
    if (opts?.ttlMs) args.push("PX", opts.ttlMs);
    if (opts?.nx) args.push("NX");
    const result = await this.redis.set(key, value, ...args);
    return result === "OK" || result === 1;
  }

  async cas(key: string, expected: string | undefined, next: string, ttlMs?: number): Promise<boolean> {
    const lua = `
      local cur = redis.call('GET', KEYS[1])
      local exp = ARGV[1] == '__nil__' and false or (cur == ARGV[1])
      if cur == false and ARGV[1] == '__nil__' then exp = true end
      if not exp then return 0 end
      if ARGV[3] ~= '' then
        redis.call('SET', KEYS[1], ARGV[2], 'PX', ARGV[3])
      else
        redis.call('SET', KEYS[1], ARGV[2])
      end
      return 1
    `;
    const result = await this.redis.eval(
      lua, 1, key,
      expected === undefined ? "__nil__" : expected,
      next,
      ttlMs !== undefined ? String(ttlMs) : "",
    );
    return result === 1;
  }

  async incr(key: string, by: number, ttlMs: number): Promise<number> {
    const lua = `
      local v = redis.call('INCRBY', KEYS[1], ARGV[1])
      if v == tonumber(ARGV[1]) then
        redis.call('PEXPIRE', KEYS[1], ARGV[2])
      end
      return v
    `;
    const result = (await this.redis.eval(lua, 1, key, String(by), String(ttlMs))) as number | null;
    if (result === null) throw new Error("Redis increment returned no result");
    return result;
  }

  async acquire(key: string, ttlMs: number): Promise<Lease | undefined> {
    const token = randomUUID();
    const lockKey = `lock:${key}`;
    const fenceKey = `fence:${key}`;
    const lua = `
      local ok = redis.call('SET', KEYS[1], ARGV[1], 'NX', 'PX', ARGV[2])
      if not ok then return nil end
      local fence = redis.call('INCR', KEYS[2])
      return fence
    `;
    const fence = (await this.redis.eval(lua, 2, lockKey, fenceKey, token, String(ttlMs))) as
      | number
      | null;
    if (fence === null) return undefined;
    return { key, token, fence: Number(fence), expiresAt: Date.now() + ttlMs };
  }

  async renew(lease: Lease, ttlMs: number): Promise<boolean> {
    const lua = `
      if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
      redis.call('PEXPIRE', KEYS[1], ARGV[2])
      return 1
    `;
    const result = await this.redis.eval(lua, 1, `lock:${lease.key}`, lease.token, String(ttlMs));
    if (result === 1) lease.expiresAt = Date.now() + ttlMs;
    return result === 1;
  }

  async release(lease: Lease): Promise<boolean> {
    const lua = `
      if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
      redis.call('DEL', KEYS[1])
      return 1
    `;
    const result = await this.redis.eval(lua, 1, `lock:${lease.key}`, lease.token);
    return result === 1;
  }

  async close(): Promise<void> {
    await this.redis.quit();
  }
}

export async function createStore(storeType?: string, redisUrl?: string): Promise<SharedStore> {
  const type = storeType ?? process.env.X402_STORE ?? "memory";
  if (!["memory", "sqlite", "redis"].includes(type))
    throw new Error("X402_STORE must be memory, sqlite or redis");
  if (type === "redis") {
    const url = redisUrl ?? process.env.REDIS_URL;
    if (!url) throw new Error("X402_STORE=redis requires REDIS_URL");
    return RedisStore.create(url);
  }
  return new MemoryStore();
}
