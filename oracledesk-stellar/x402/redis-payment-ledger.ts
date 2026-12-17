/**
 * #343: payment ledger in Redis, shared by every x402 replica.
 *
 * Layout (prefix `x402:` by default; one Redis primary, no Cluster):
 * - `x402:pay:{id}`           hash, one field per `PaymentEntry` field.
 *                             `responseBody` is base64 (the exact verified
 *                             bytes, #89); `auths` is JSON; numbers decimal.
 * - `x402:pay:active`         zset of `verifying`/`settling` ids by updatedAt.
 * - `x402:pay:state:{state}`  zset per state by updatedAt (listByState and
 *                             countByState).
 * - `x402:refund:{id}`, `x402:refunds`  refund records and their index.
 *
 * Every claim and transition is one Lua script: the from-state, the fence
 * and the lock check happen atomically with the write. Timestamps written by
 * scripts come from Redis `TIME`, so replica clock skew cannot reorder them.
 * Terminal rows get `PEXPIRE` = `X402_LEDGER_RETENTION_DAYS` (default 30);
 * their `fence:pay:{id}` key is kept one day longer, so a fence never
 * restarts while its row exists.
 */
import {
  LedgerConflict,
  allowedPatch,
  type FencedTransition,
  type PaymentClaim,
  type PaymentEntry,
  type PaymentLedger,
  type PaymentState,
  type RefundRecord,
  type RefundState,
  type RefundStore,
} from "./payment-ledger.js";
import type { RedisLike } from "./store.js";

/** States whose rows expire after the retention period. */
export const TERMINAL_STATES: readonly PaymentState[] = [
  "delivered",
  "failed",
  "failed_final",
  "refunded",
];
const ALL_STATES: readonly PaymentState[] = [
  "verifying",
  "settling",
  "settled",
  "delivered",
  "failed",
  "failed_unconfirmed",
  "failed_final",
  "needs_operator",
  "indeterminate",
  "refund_pending",
  "refunding",
  "refunded",
  "refund_failed",
];
const NUMERIC = new Set<keyof PaymentEntry>([
  "maxLedger",
  "settledAt",
  "refundAttempts",
  "reconciledAt",
  "expiresAt",
  "createdAt",
  "updatedAt",
  "fence",
  "settleStartedAt",
]);
const BOOLEAN = new Set<keyof PaymentEntry>(["refundReview", "receiptBackfilled"]);
const DAY_MS = 86_400_000;
const LOST_ROW_ERROR =
  "Ledger row missing for a payment that was leased before (possible Redis data loss); inspect before reconciliation";

export class LedgerRecordTooLarge extends Error {
  override name = "LedgerRecordTooLarge";
}

export interface RedisPaymentLedgerOptions {
  /** Key prefix, default `x402:`. */
  prefix?: string;
  /** Retention of terminal rows (`X402_LEDGER_RETENTION_DAYS`, default 30). */
  retentionMs?: number;
  /**
   * Cap on `responseBody` and on the decoded `traceBytes`, each
   * (`X402_REDIS_MAX_RECORD_BYTES`, default 1 MiB).
   */
  maxRecordBytes?: number;
  /** Lock key prefix written by `PaymentLeases` (default `lock:pay:`). */
  lockPrefix?: string;
  /** Fence key prefix written by `PaymentLeases` (default `fence:pay:`). */
  fencePrefix?: string;
}

const TIME_LUA = `
local t = redis.call('TIME')
local now = tonumber(t[1]) * 1000 + math.floor(tonumber(t[2]) / 1000)
`;

// KEYS: hash, active, state:verifying, state:indeterminate
// ARGV: id, fence|'' , lost-row error, field/value pairs...
const CLAIM_LUA = `
if redis.call('EXISTS', KEYS[1]) == 1 then
  return {0, redis.call('HGETALL', KEYS[1])}
end
${TIME_LUA}
local fields = {}
for i = 4, #ARGV do fields[#fields + 1] = ARGV[i] end
local state = 'verifying'
local fence = tonumber(ARGV[2])
if fence then
  fields[#fields + 1] = 'fence'
  fields[#fields + 1] = ARGV[2]
  -- Fences start at 1. A higher first fence means an earlier lease on this
  -- payment whose row is gone: never treat that payment as new.
  if fence > 1 then
    state = 'indeterminate'
    fields[#fields + 1] = 'error'
    fields[#fields + 1] = ARGV[3]
  end
end
fields[#fields + 1] = 'state'
fields[#fields + 1] = state
fields[#fields + 1] = 'createdAt'
fields[#fields + 1] = tostring(now)
fields[#fields + 1] = 'updatedAt'
fields[#fields + 1] = tostring(now)
redis.call('HSET', KEYS[1], unpack(fields))
if state == 'verifying' then
  redis.call('ZADD', KEYS[2], now, ARGV[1])
  redis.call('ZADD', KEYS[3], now, ARGV[1])
  return {1, redis.call('HGETALL', KEYS[1])}
end
redis.call('ZADD', KEYS[4], now, ARGV[1])
return {0, redis.call('HGETALL', KEYS[1])}
`;

// KEYS: hash, active, fence key
// ARGV: id, state-set prefix, to, fence|'', owner|'', retentionMs,
//       terminal '1'|'0', n, from states (n), field/value pairs...
const TRANSITION_LUA = `
local cur = redis.call('HMGET', KEYS[1], 'state', 'fence')
local state = cur[1]
if not state then return {'conflict', 'missing'} end
local n = tonumber(ARGV[8])
local allowed = false
for i = 9, 8 + n do
  if ARGV[i] == state then allowed = true end
end
if not allowed then return {'conflict', 'state:' .. state} end
local to = ARGV[3]
local fields = {}
if ARGV[4] ~= '' then
  local f = tonumber(ARGV[4])
  local stored = tonumber(cur[2] or '0') or 0
  if stored > f then return {'conflict', 'stale_fence'} end
  if stored < f and state ~= 'verifying' and not (state == 'settling' and to == 'indeterminate') then
    return {'conflict', 'takeover:' .. state}
  end
  if stored ~= f then
    fields[#fields + 1] = 'fence'
    fields[#fields + 1] = ARGV[4]
  end
  if ARGV[5] ~= '' then
    fields[#fields + 1] = 'owner'
    fields[#fields + 1] = ARGV[5]
  end
end
${TIME_LUA}
for i = 9 + n, #ARGV do fields[#fields + 1] = ARGV[i] end
fields[#fields + 1] = 'state'
fields[#fields + 1] = to
fields[#fields + 1] = 'updatedAt'
fields[#fields + 1] = tostring(now)
redis.call('HSET', KEYS[1], unpack(fields))
redis.call('ZREM', ARGV[2] .. state, ARGV[1])
redis.call('ZADD', ARGV[2] .. to, now, ARGV[1])
if to == 'verifying' or to == 'settling' then
  redis.call('ZADD', KEYS[2], now, ARGV[1])
else
  redis.call('ZREM', KEYS[2], ARGV[1])
end
if ARGV[7] == '1' then
  local ttl = tonumber(ARGV[6])
  redis.call('PEXPIRE', KEYS[1], ttl)
  if redis.call('EXISTS', KEYS[3]) == 1 then
    redis.call('PEXPIRE', KEYS[3], ttl + ${DAY_MS})
  end
else
  redis.call('PERSIST', KEYS[1])
  redis.call('PERSIST', KEYS[3])
end
return {'ok', redis.call('HGETALL', KEYS[1])}
`;

// KEYS: state sets. ARGV: olderThanMs, limit. Returns one HGETALL per row.
const LIST_LUA = `
${TIME_LUA}
local out = {}
for _, key in ipairs(KEYS) do
  local ids = redis.call('ZRANGEBYSCORE', key, '-inf', now - tonumber(ARGV[1]), 'LIMIT', 0, tonumber(ARGV[2]))
  for _, id in ipairs(ids) do
    local h = redis.call('HGETALL', ARGV[3] .. id)
    if #h == 0 then redis.call('ZREM', key, id) else out[#out + 1] = h end
  end
end
return out
`;

// KEYS: state sets (all states). ARGV: retentionMs, n terminal, terminal set keys...
const COUNT_LUA = `
${TIME_LUA}
local n = tonumber(ARGV[2])
for i = 3, 2 + n do
  redis.call('ZREMRANGEBYSCORE', ARGV[i], '-inf', '(' .. (now - tonumber(ARGV[1])))
end
local out = {}
for _, key in ipairs(KEYS) do out[#out + 1] = redis.call('ZCARD', key) end
return out
`;

// KEYS: active. ARGV: olderThanMs, hash prefix, lock prefix, state-set prefix, error
const RECONCILE_LUA = `
${TIME_LUA}
local ids = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', now - tonumber(ARGV[1]))
local count = 0
for _, id in ipairs(ids) do
  local hash = ARGV[2] .. id
  local state = redis.call('HGET', hash, 'state')
  if not state or (state ~= 'verifying' and state ~= 'settling') then
    redis.call('ZREM', KEYS[1], id)
  elseif redis.call('EXISTS', ARGV[3] .. id) == 0 then
    -- No lock: the owner's lease expired, so the row is abandoned.
    redis.call('HSET', hash, 'state', 'indeterminate', 'error', ARGV[5], 'updatedAt', tostring(now))
    redis.call('ZREM', KEYS[1], id)
    redis.call('ZREM', ARGV[4] .. state, id)
    redis.call('ZADD', ARGV[4] .. 'indeterminate', now, id)
    count = count + 1
  end
end
return count
`;

// KEYS: refund hash, refunds zset. ARGV: paymentId, createdAt, field/value pairs...
const REFUND_INSERT_LUA = `
if redis.call('EXISTS', KEYS[1]) == 1 then return 0 end
local fields = {}
for i = 3, #ARGV do fields[#fields + 1] = ARGV[i] end
redis.call('HSET', KEYS[1], unpack(fields))
redis.call('ZADD', KEYS[2], tonumber(ARGV[2]), ARGV[1])
return 1
`;
// KEYS: refund hash. ARGV: field/value pairs...
const REFUND_UPDATE_LUA = `
if redis.call('EXISTS', KEYS[1]) == 0 then return false end
redis.call('HSET', KEYS[1], unpack(ARGV))
return redis.call('HGETALL', KEYS[1])
`;

function pairsToRecord(flat: unknown): Record<string, string> {
  const arr = flat as string[];
  const out: Record<string, string> = {};
  for (let i = 0; i + 1 < arr.length; i += 2) out[arr[i]!] = arr[i + 1]!;
  return out;
}

function encodeField(key: keyof PaymentEntry, value: unknown): string {
  if (key === "responseBody") return Buffer.from(String(value), "utf8").toString("base64");
  if (key === "auths") return JSON.stringify(value);
  if (BOOLEAN.has(key)) return value ? "1" : "0";
  return String(value);
}

export function decodeEntry(hash: Record<string, string>): PaymentEntry | undefined {
  if (!hash.state) return undefined;
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(hash)) {
    const key = k as keyof PaymentEntry;
    if (key === "responseBody") out[k] = Buffer.from(v, "base64").toString("utf8");
    else if (key === "auths") out[k] = JSON.parse(v);
    else if (BOOLEAN.has(key)) out[k] = v === "1";
    else if (NUMERIC.has(key)) out[k] = Number(v);
    else out[k] = v;
  }
  return out as unknown as PaymentEntry;
}

export class RedisPaymentLedger implements PaymentLedger {
  readonly refunds: RefundStore;
  private readonly prefix: string;
  private readonly retentionMs: number;
  private readonly maxRecordBytes: number;
  private readonly lockPrefix: string;
  private readonly fencePrefix: string;

  constructor(
    private readonly redis: RedisLike,
    opts: RedisPaymentLedgerOptions = {},
  ) {
    this.prefix = opts.prefix ?? "x402:";
    this.retentionMs = opts.retentionMs ?? 30 * DAY_MS;
    this.maxRecordBytes = opts.maxRecordBytes ?? 1024 * 1024;
    this.lockPrefix = opts.lockPrefix ?? "lock:pay:";
    this.fencePrefix = opts.fencePrefix ?? "fence:pay:";
    if (!Number.isSafeInteger(this.retentionMs) || this.retentionMs <= 0)
      throw new Error("Ledger retention must be a positive number of ms");
    if (!Number.isSafeInteger(this.maxRecordBytes) || this.maxRecordBytes <= 0)
      throw new Error("Max record bytes must be a positive integer");
    this.refunds = new RedisRefundStore(redis, this.prefix);
  }

  private hashKey(id: string) {
    return `${this.prefix}pay:${id}`;
  }
  private get activeKey() {
    return `${this.prefix}pay:active`;
  }
  private get statePrefix() {
    return `${this.prefix}pay:state:`;
  }

  private checkSize(e: Partial<PaymentEntry>) {
    const body = e.responseBody === undefined ? 0 : Buffer.byteLength(e.responseBody, "utf8");
    const trace = e.traceBytes === undefined ? 0 : Buffer.from(e.traceBytes, "base64").byteLength;
    if (body > this.maxRecordBytes || trace > this.maxRecordBytes)
      throw new LedgerRecordTooLarge(
        `Payment record exceeds ${this.maxRecordBytes} bytes (X402_REDIS_MAX_RECORD_BYTES)`,
      );
  }

  private fields(e: Partial<PaymentEntry>): string[] {
    const out: string[] = [];
    for (const [k, v] of Object.entries(e)) {
      if (v === undefined) continue;
      out.push(k, encodeField(k as keyof PaymentEntry, v));
    }
    return out;
  }

  async claim(e: PaymentClaim, fence?: number) {
    this.checkSize(e);
    const { state: _s, createdAt: _c, updatedAt: _u, fence: _f, ...rest } =
      e as PaymentClaim & Partial<PaymentEntry>;
    const [created, flat] = (await this.redis.eval(
      CLAIM_LUA,
      4,
      this.hashKey(e.paymentId),
      this.activeKey,
      `${this.statePrefix}verifying`,
      `${this.statePrefix}indeterminate`,
      e.paymentId,
      fence === undefined ? "" : String(fence),
      LOST_ROW_ERROR,
      ...this.fields(rest),
    )) as [number, unknown];
    return { created: created === 1, entry: decodeEntry(pairsToRecord(flat))! };
  }

  async get(id: string) {
    const flat = await this.redis.call("HGETALL", this.hashKey(id));
    return decodeEntry(pairsToRecord(flat));
  }

  async transition(
    id: string,
    from: PaymentState[],
    to: PaymentState,
    patch: Partial<PaymentEntry> = {},
    f?: FencedTransition,
  ) {
    const writable = allowedPatch(patch);
    this.checkSize(writable);
    const [status, detail] = (await this.redis.eval(
      TRANSITION_LUA,
      3,
      this.hashKey(id),
      this.activeKey,
      `${this.fencePrefix}${id}`,
      id,
      this.statePrefix,
      to,
      f ? String(f.fence) : "",
      f?.owner ?? "",
      String(this.retentionMs),
      TERMINAL_STATES.includes(to) ? "1" : "0",
      String(from.length),
      ...from,
      ...this.fields(writable),
    )) as [string, unknown];
    if (status !== "ok")
      throw new LedgerConflict(`Payment ${id}: ${String(detail)}`);
    return decodeEntry(pairsToRecord(detail))!;
  }

  async reconcileStuck(olderThanMs: number) {
    // The lock check is inside the script, so `opts.isLeaseHeld` is not needed.
    return Number(
      await this.redis.eval(
        RECONCILE_LUA,
        1,
        this.activeKey,
        String(Math.max(0, olderThanMs)),
        `${this.prefix}pay:`,
        this.lockPrefix,
        this.statePrefix,
        "Interrupted payment; inspect before reconciliation",
      ),
    );
  }

  async listByState(states: PaymentState[], olderThanMs: number, limit: number) {
    if (!states.length || limit <= 0) return [];
    const rows = (await this.redis.eval(
      LIST_LUA,
      states.length,
      ...states.map((s) => `${this.statePrefix}${s}`),
      String(Math.max(0, olderThanMs)),
      String(limit),
      `${this.prefix}pay:`,
    )) as unknown[];
    return rows
      .map((r) => decodeEntry(pairsToRecord(r))!)
      .filter((e) => states.includes(e.state))
      .sort((a, b) => a.updatedAt - b.updatedAt)
      .slice(0, limit);
  }

  async countByState() {
    const counts = (await this.redis.eval(
      COUNT_LUA,
      ALL_STATES.length,
      ...ALL_STATES.map((s) => `${this.statePrefix}${s}`),
      String(this.retentionMs),
      String(TERMINAL_STATES.length),
      ...TERMINAL_STATES.map((s) => `${this.statePrefix}${s}`),
    )) as number[];
    const out: Partial<Record<PaymentState, number>> = {};
    ALL_STATES.forEach((s, i) => {
      if (counts[i]) out[s] = Number(counts[i]);
    });
    return out;
  }

  /** The connection belongs to the `RedisStore`, which closes it. */
  close() {}
}

const REFUND_NUMERIC = new Set(["createdAt", "updatedAt"]);
class RedisRefundStore implements RefundStore {
  constructor(
    private readonly redis: RedisLike,
    private readonly prefix: string,
  ) {}
  private key(paymentId: string) {
    return `${this.prefix}refund:${paymentId}`;
  }
  private get indexKey() {
    return `${this.prefix}refunds`;
  }
  private static fields(r: Partial<RefundRecord>): string[] {
    return Object.entries(r)
      .filter(([, v]) => v !== undefined)
      .flatMap(([k, v]) => [k, String(v)]);
  }
  private static decode(flat: unknown): RefundRecord | undefined {
    const h = pairsToRecord(flat);
    if (!h.refundId) return undefined;
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(h)) out[k] = REFUND_NUMERIC.has(k) ? Number(v) : v;
    return out as unknown as RefundRecord;
  }
  async insert(r: RefundRecord) {
    return (
      (await this.redis.eval(
        REFUND_INSERT_LUA,
        2,
        this.key(r.paymentId),
        this.indexKey,
        r.paymentId,
        String(r.createdAt),
        ...RedisRefundStore.fields(r),
      )) === 1
    );
  }
  async get(paymentId: string) {
    return RedisRefundStore.decode(await this.redis.call("HGETALL", this.key(paymentId)));
  }
  async update(
    paymentId: string,
    patch: Partial<Omit<RefundRecord, "refundId" | "paymentId" | "createdAt">>,
  ) {
    const { refundId: _r, paymentId: _p, createdAt: _c, ...rest } = patch as Partial<RefundRecord>;
    const flat = await this.redis.eval(
      REFUND_UPDATE_LUA,
      1,
      this.key(paymentId),
      ...RedisRefundStore.fields({ ...rest, updatedAt: Date.now() }),
    );
    const r = flat ? RedisRefundStore.decode(flat) : undefined;
    if (!r) throw new LedgerConflict(`Refund for ${paymentId}: not found`);
    return r;
  }
  private async all(): Promise<RefundRecord[]> {
    const ids = (await this.redis.call("ZRANGE", this.indexKey, 0, -1)) as string[];
    const out: RefundRecord[] = [];
    for (const id of ids) {
      const r = await this.get(id);
      if (r) out.push(r);
    }
    return out;
  }
  async sumSince(since: number) {
    let sum = 0n;
    for (const r of await this.all())
      if (r.createdAt > since && r.state !== "rejected") sum += BigInt(r.amount);
    return sum;
  }
  async list(state: RefundState | undefined, cursor: number, limit: number) {
    const all = (await this.all())
      .filter((r) => !state || r.state === state)
      .sort((a, b) => a.createdAt - b.createdAt || a.refundId.localeCompare(b.refundId));
    return {
      items: all.slice(cursor, cursor + limit),
      next: cursor + limit < all.length ? cursor + limit : undefined,
    };
  }
}

/**
 * Fails unless Redis persists with AOF and `appendfsync` is `everysec` or
 * `always`, unless `X402_ALLOW_VOLATILE_REDIS=1`. Without AOF a restart can
 * forget settled payments (and their fences), which breaks at-most-once.
 */
export async function assertRedisDurable(
  redis: RedisLike,
  allowVolatile: boolean,
): Promise<{ aof: boolean; appendfsync?: string }> {
  const info = String(await redis.call("INFO", "persistence"));
  const aof = /^aof_enabled:1\r?$/m.test(info);
  let appendfsync: string | undefined;
  try {
    const reply = (await redis.call("CONFIG", "GET", "appendfsync")) as string[];
    appendfsync = reply[1];
  } catch {
    // CONFIG may be renamed or disabled on managed Redis; AOF is still checked.
  }
  const fsyncOk = appendfsync === undefined || appendfsync === "everysec" || appendfsync === "always";
  if ((!aof || !fsyncOk) && !allowVolatile)
    throw new Error(
      `Redis must run with appendonly yes and appendfsync everysec|always for X402_STORE=redis ` +
        `(aof_enabled=${aof ? 1 : 0}, appendfsync=${appendfsync ?? "unknown"}); ` +
        `set X402_ALLOW_VOLATILE_REDIS=1 only for tests`,
    );
  return { aof, appendfsync };
}
