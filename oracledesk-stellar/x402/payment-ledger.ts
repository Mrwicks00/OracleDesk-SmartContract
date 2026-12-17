import { createHash } from "node:crypto";
import { chmodSync } from "node:fs";
import Database from "better-sqlite3";
import {
  Networks,
  TransactionBuilder,
  FeeBumpTransaction,
} from "@stellar/stellar-sdk";
import type { PaymentPayload } from "@x402/core/types";

export type PaymentState =
  | "verifying"
  | "settling"
  | "settled"
  | "delivered"
  | "failed"
  | "failed_unconfirmed"
  | "failed_final"
  | "needs_operator"
  | "indeterminate"
  // Refund pipeline (refunds.ts): settled-but-undelivered payments past the
  // redelivery window. Every step is a ledger CAS.
  | "refund_pending"
  | "refunding"
  | "refunded"
  | "refund_failed";

export interface AuthCredential {
  address: string;
  nonce: string;
  expirationLedger: number;
}

export interface PaymentEntry {
  paymentId: string;
  traceId: string;
  traceHash: string;
  network: string;
  payTo: string;
  amount: string;
  asset: string;
  payer?: string;
  state: PaymentState;
  settlementTx?: string;
  facilitatorTx?: string;
  innerTxHash?: string;
  maxLedger?: number;
  auths?: AuthCredential[];
  paymentResponseHeader?: string;
  responseBody?: string;
  traceBytes?: string;
  requirementsKey?: string;
  error?: string;
  /** Unix milliseconds when settlement was recorded; starts the redelivery window. */
  settledAt?: number;
  refundId?: string;
  /** Hash of the confirmed refund transaction. */
  refundTx?: string;
  refundAttempts?: number;
  refundLastError?: string;
  /** Above the auto-approve threshold or the window cap: waits for an operator. */
  refundReview?: boolean;
  reconciledAt?: number;
  reconcileReason?: string;
  /** #330: signed `oracledesk-x402-receipt-v1`, issued once in the settled CAS. */
  receipt?: string;
  /** #330: receipt issued lazily on replay for a pre-receipt settlement. */
  receiptBackfilled?: boolean;
  /**
   * #343: fencing token of the lease that last wrote this entry. A fenced
   * transition with a lower fence is refused (`LedgerConflict`).
   */
  fence?: number;
  /** #343: replica that last wrote this entry (`X402_INSTANCE_ID` or hostname). */
  owner?: string;
  /** #343: unix ms of the durable verifying -> settling CAS. */
  settleStartedAt?: number;
  expiresAt: number;
  createdAt: number;
  updatedAt: number;
}
export type PaymentClaim = Omit<
  PaymentEntry,
  "state" | "createdAt" | "updatedAt"
>;
/**
 * #343: the lease a transition is made under. `fence` comes from
 * `PaymentLeases.acquire` and increases monotonically per payment.
 */
export interface FencedTransition {
  fence: number;
  owner?: string;
}
export interface ReconcileOptions {
  /**
   * True while some replica holds the payment's lease. Rows whose lease is
   * held are live and never reconciled. The Redis ledger checks the lock key
   * inside its script instead.
   */
  isLeaseHeld?: (paymentId: string) => Promise<boolean>;
}
export interface PaymentLedger {
  /**
   * Creates the entry in `verifying`, or returns the existing one unchanged.
   * `fence` is stored on a created entry.
   */
  claim(
    entry: PaymentClaim,
    fence?: number,
  ): Promise<{ created: boolean; entry: PaymentEntry }>;
  /**
   * CAS on `from`. With `f`, the fencing rule applies too (see `checkFence`).
   * Unfenced transitions are for single-owner paths (replay, refunds,
   * reconciliation) that never move a live payment.
   */
  transition(
    id: string,
    from: PaymentState[],
    to: PaymentState,
    patch?: Partial<PaymentEntry>,
    f?: FencedTransition,
  ): Promise<PaymentEntry>;
  get(id: string): Promise<PaymentEntry | undefined>;
  /**
   * Moves `verifying`/`settling` entries not updated for `olderThanMs` to
   * `indeterminate`, skipping every entry whose lease is still held.
   */
  reconcileStuck(olderThanMs: number, opts?: ReconcileOptions): Promise<number>;
  /** Entries in `states` not updated for `olderThanMs`, oldest first. */
  listByState(
    states: PaymentState[],
    olderThanMs: number,
    limit: number,
  ): Promise<PaymentEntry[]>;
  /** Refund records: one per payment (`payment_id` is unique). */
  refunds: RefundStore;
  /** #328: entries per state, sampled by the metrics scrape (not per request). */
  countByState(): Promise<Partial<Record<PaymentState, number>>>;
  close(): void;
}

export type RefundState =
  | "review"
  | "pending"
  | "submitted"
  | "succeeded"
  | "failed"
  | "rejected";
export interface RefundRecord {
  refundId: string;
  paymentId: string;
  state: RefundState;
  amount: string;
  asset: string;
  payer: string;
  /** Hash and signed XDR, persisted *before* `sendTransaction`. */
  txHash?: string;
  txXdr?: string;
  createdAt: number;
  updatedAt: number;
}
export interface RefundStore {
  /** Inserts; `false` if the payment already has a refund record. */
  insert(r: RefundRecord): Promise<boolean>;
  get(paymentId: string): Promise<RefundRecord | undefined>;
  update(
    paymentId: string,
    patch: Partial<Omit<RefundRecord, "refundId" | "paymentId" | "createdAt">>,
  ): Promise<RefundRecord>;
  /** Sum of `amount` over records created after `since`, excluding rejected ones. */
  sumSince(since: number): Promise<bigint>;
  list(
    state: RefundState | undefined,
    cursor: number,
    limit: number,
  ): Promise<{ items: RefundRecord[]; next?: number }>;
}
export class LedgerConflict extends Error {
  override name = "LedgerConflict";
}

/** States a lease takeover may start from (#343). */
export const LIVE_STATES: readonly PaymentState[] = ["verifying", "settling"];

/**
 * #343 fencing rule, shared by every ledger (the Redis Lua script implements
 * the same rule):
 * - a stored fence above `f.fence` is a stale owner: refused;
 * - an equal fence is the current owner: allowed;
 * - a higher fence is a takeover, allowed only from `verifying`, or from
 *   `settling` to `indeterminate` (the previous owner may already have
 *   broadcast the transaction, so a settling row never settles again).
 */
export function checkFence(
  id: string,
  stored: Pick<PaymentEntry, "state" | "fence">,
  to: PaymentState,
  f: FencedTransition | undefined,
): void {
  if (!f) return;
  const current = stored.fence ?? 0;
  if (current > f.fence)
    throw new LedgerConflict(
      `Payment ${id}: stale fence ${f.fence} (current ${current})`,
    );
  if (
    current < f.fence &&
    stored.state !== "verifying" &&
    !(stored.state === "settling" && to === "indeterminate")
  )
    throw new LedgerConflict(
      `Payment ${id}: takeover from ${stored.state} to ${to} refused`,
    );
}
/** Patchable fields: identity, expiry, fence and owner are immutable here. */
export const PATCH_FIELDS = [
  "payer",
  "settlementTx",
  "facilitatorTx",
  "innerTxHash",
  "maxLedger",
  "auths",
  "paymentResponseHeader",
  "responseBody",
  "error",
  "reconciledAt",
  "reconcileReason",
  "settledAt",
  "refundId",
  "refundTx",
  "refundAttempts",
  "refundLastError",
  "refundReview",
  "receipt",
  "receiptBackfilled",
  "settleStartedAt",
] as const satisfies readonly (keyof PaymentEntry)[];

/** The part of `patch` a transition may write, without undefined values. */
export function allowedPatch(patch: Partial<PaymentEntry>): Partial<PaymentEntry> {
  const out: Record<string, unknown> = {};
  for (const k of PATCH_FIELDS) if (patch[k] !== undefined) out[k] = patch[k];
  return out as Partial<PaymentEntry>;
}

function updated(
  entry: PaymentEntry,
  to: PaymentState,
  patch: Partial<PaymentEntry>,
  f?: FencedTransition,
): PaymentEntry {
  // Identity and expiry are immutable, even if an adapter passes a broad patch.
  return {
    ...entry,
    ...allowedPatch(patch),
    // An equal fence is the current owner: only a takeover rewrites it.
    ...(f && f.fence !== (entry.fence ?? 0) ? { fence: f.fence } : {}),
    ...(f?.owner ? { owner: f.owner } : {}),
    state: to,
    updatedAt: Date.now(),
  };
}
class MemoryRefundStore implements RefundStore {
  private records = new Map<string, RefundRecord>();
  async insert(r: RefundRecord) {
    if (this.records.has(r.paymentId)) return false;
    this.records.set(r.paymentId, structuredClone(r));
    return true;
  }
  async get(id: string) {
    const r = this.records.get(id);
    return r && structuredClone(r);
  }
  async update(id: string, patch: Partial<RefundRecord>) {
    const r = this.records.get(id);
    if (!r) throw new LedgerConflict(`Refund for ${id}: not found`);
    const next = { ...r, ...patch, updatedAt: Date.now() };
    this.records.set(id, next);
    return structuredClone(next);
  }
  async sumSince(since: number) {
    let sum = 0n;
    for (const r of this.records.values())
      if (r.createdAt > since && r.state !== "rejected") sum += BigInt(r.amount);
    return sum;
  }
  async list(state: RefundState | undefined, cursor: number, limit: number) {
    const all = [...this.records.values()]
      .filter((r) => !state || r.state === state)
      .sort((a, b) => a.createdAt - b.createdAt || a.refundId.localeCompare(b.refundId));
    const items = all.slice(cursor, cursor + limit).map((r) => structuredClone(r));
    return { items, next: cursor + limit < all.length ? cursor + limit : undefined };
  }
}

/**
 * Marks one stale live entry indeterminate unless its lease is held. The
 * transition is fenced at the fence read here, so an owner that took the
 * lease and re-fenced the row in between makes this a no-op.
 */
async function reconcileOne(
  ledger: PaymentLedger,
  id: string,
  e: PaymentEntry,
  opts: ReconcileOptions,
): Promise<boolean> {
  if (opts.isLeaseHeld && (await opts.isLeaseHeld(id))) return false;
  try {
    await ledger.transition(
      id,
      [e.state],
      "indeterminate",
      { error: "Interrupted payment; inspect before reconciliation" },
      { fence: e.fence ?? 0 },
    );
    return true;
  } catch (error) {
    if (error instanceof LedgerConflict) return false;
    throw error;
  }
}

export class MemoryPaymentLedger implements PaymentLedger {
  private entries = new Map<string, PaymentEntry>();
  readonly refunds: RefundStore = new MemoryRefundStore();
  async claim(e: PaymentClaim, fence?: number) {
    const existing = this.entries.get(e.paymentId);
    if (existing) return { created: false, entry: structuredClone(existing) };
    const entry: PaymentEntry = {
      ...e,
      ...(fence !== undefined ? { fence } : {}),
      state: "verifying",
      createdAt: Date.now(),
      updatedAt: Date.now(),
    };
    this.entries.set(e.paymentId, structuredClone(entry));
    return { created: true, entry };
  }
  async get(id: string) {
    const e = this.entries.get(id);
    return e && structuredClone(e);
  }
  async transition(
    id: string,
    from: PaymentState[],
    to: PaymentState,
    patch: Partial<PaymentEntry> = {},
    f?: FencedTransition,
  ) {
    const e = this.entries.get(id);
    if (!e || !from.includes(e.state))
      throw new LedgerConflict(`Payment ${id}: state conflict`);
    checkFence(id, e, to, f);
    const next = updated(e, to, patch, f);
    this.entries.set(id, next);
    return structuredClone(next);
  }
  async reconcileStuck(olderThanMs: number, opts: ReconcileOptions = {}) {
    let count = 0;
    for (const [id, e] of [...this.entries])
      if (
        LIVE_STATES.includes(e.state) &&
        e.updatedAt <= Date.now() - olderThanMs &&
        (await reconcileOne(this, id, e, opts))
      )
        count++;
    return count;
  }
  async listByState(states: PaymentState[], olderThanMs: number, limit: number) {
    const cutoff = Date.now() - olderThanMs;
    return [...this.entries.values()]
      .filter((e) => states.includes(e.state) && e.updatedAt <= cutoff)
      .sort((a, b) => a.updatedAt - b.updatedAt)
      .slice(0, limit)
      .map((e) => structuredClone(e));
  }
  async countByState() {
    const counts: Partial<Record<PaymentState, number>> = {};
    for (const e of this.entries.values())
      counts[e.state] = (counts[e.state] ?? 0) + 1;
    return counts;
  }
  close() {}
}

/**
 * Current SQLite schema version.
 * v2: refunds table (#279). v3: `fence`, `owner`, `settle_started_at`
 * columns on `payments` (#343; the issue calls it "v2", which #279 took).
 */
export const LEDGER_SCHEMA_VERSION = 3;
const MIGRATIONS: Record<number, string> = {
  // v1 -> v2
  1: `CREATE TABLE IF NOT EXISTS refunds (
        refund_id TEXT PRIMARY KEY, payment_id TEXT NOT NULL UNIQUE,
        state TEXT NOT NULL, amount TEXT NOT NULL, asset TEXT NOT NULL,
        payer TEXT NOT NULL, tx_hash TEXT, tx_xdr TEXT,
        created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
      );
      CREATE INDEX IF NOT EXISTS payments_state_updated ON payments(state, updated_at);`,
  // v2 -> v3: the fence is a column so the CAS can compare it in SQL.
  2: `ALTER TABLE payments ADD COLUMN fence INTEGER;
      ALTER TABLE payments ADD COLUMN owner TEXT;
      ALTER TABLE payments ADD COLUMN settle_started_at INTEGER;`,
};
export class SqlitePaymentLedger implements PaymentLedger {
  private db: Database.Database;
  readonly refunds: RefundStore;
  constructor(path: string) {
    this.db = new Database(path);
    try {
      if (path !== ":memory:") chmodSync(path, 0o600);
      this.db.pragma("journal_mode = WAL");
      this.db.pragma("synchronous = FULL");
      this.db.transaction(() => {
        this.db.exec(`CREATE TABLE IF NOT EXISTS schema_version (version INTEGER PRIMARY KEY);
          INSERT INTO schema_version SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM schema_version);
          CREATE TABLE IF NOT EXISTS payments (payment_id TEXT PRIMARY KEY, state TEXT NOT NULL, updated_at INTEGER NOT NULL, entry TEXT NOT NULL);
          CREATE INDEX IF NOT EXISTS payments_state ON payments(state);`);
        const versions = this.db
          .prepare("SELECT version FROM schema_version")
          .all() as { version: number }[];
        let version = versions[0]?.version;
        if (
          versions.length !== 1 ||
          version === undefined ||
          version < 1 ||
          version > LEDGER_SCHEMA_VERSION
        )
          throw new Error("Unsupported payment ledger schema");
        // Each step runs once, in order, inside this IMMEDIATE transaction.
        for (; version < LEDGER_SCHEMA_VERSION; version++)
          this.db.exec(MIGRATIONS[version]!);
        this.db.prepare("UPDATE schema_version SET version = ?").run(version);
      }).immediate();
    } catch (error) {
      this.db.close();
      throw error;
    }
    this.refunds = new SqliteRefundStore(this.db);
  }
  async claim(e: PaymentClaim, fence?: number) {
    const entry: PaymentEntry = {
      ...e,
      ...(fence !== undefined ? { fence } : {}),
      state: "verifying",
      createdAt: Date.now(),
      updatedAt: Date.now(),
    };
    const result = this.db
      .prepare(
        "INSERT OR IGNORE INTO payments (payment_id, state, updated_at, entry, fence, owner) VALUES (?, ?, ?, ?, ?, ?)",
      )
      .run(
        e.paymentId,
        entry.state,
        entry.updatedAt,
        JSON.stringify(entry),
        entry.fence ?? null,
        entry.owner ?? null,
      );
    return {
      created: result.changes === 1,
      entry: (await this.get(e.paymentId))!,
    };
  }
  async get(id: string) {
    const row = this.db
      .prepare("SELECT entry FROM payments WHERE payment_id = ?")
      .get(id) as { entry: string } | undefined;
    return row && (JSON.parse(row.entry) as PaymentEntry);
  }
  async transition(
    id: string,
    from: PaymentState[],
    to: PaymentState,
    patch: Partial<PaymentEntry> = {},
    f?: FencedTransition,
  ) {
    return this.db.transaction(() => {
      const row = this.db
        .prepare("SELECT entry FROM payments WHERE payment_id = ?")
        .get(id) as { entry: string } | undefined;
      const e: PaymentEntry | undefined = row && JSON.parse(row.entry);
      if (!e || !from.includes(e.state))
        throw new LedgerConflict(`Payment ${id}: state conflict`);
      checkFence(id, e, to, f);
      const next = updated(e, to, patch, f);
      const result = this.db
        .prepare(
          `UPDATE payments SET state=?, updated_at=?, entry=?, fence=?, owner=?, settle_started_at=?
           WHERE payment_id=? AND state=? AND COALESCE(fence, 0)=?`,
        )
        .run(
          to,
          next.updatedAt,
          JSON.stringify(next),
          next.fence ?? null,
          next.owner ?? null,
          next.settleStartedAt ?? null,
          id,
          e.state,
          e.fence ?? 0,
        );
      if (result.changes !== 1)
        throw new LedgerConflict(`Payment ${id}: state conflict`);
      return next;
    })();
  }
  async reconcileStuck(olderThanMs: number, opts: ReconcileOptions = {}) {
    const rows = this.db
      .prepare(
        "SELECT entry FROM payments WHERE state IN ('verifying','settling') AND updated_at <= ?",
      )
      .all(Date.now() - olderThanMs) as { entry: string }[];
    let count = 0;
    for (const row of rows) {
      const e = JSON.parse(row.entry) as PaymentEntry;
      if (await reconcileOne(this, e.paymentId, e, opts)) count++;
    }
    return count;
  }
  async listByState(states: PaymentState[], olderThanMs: number, limit: number) {
    if (!states.length) return [];
    const rows = this.db
      .prepare(
        `SELECT entry FROM payments WHERE state IN (${states.map(() => "?").join(",")}) AND updated_at <= ? ORDER BY updated_at ASC LIMIT ?`,
      )
      .all(...states, Date.now() - olderThanMs, limit) as { entry: string }[];
    return rows.map((r) => JSON.parse(r.entry) as PaymentEntry);
  }
  async countByState() {
    // Index-only GROUP BY over `payments_state`; run on scrape only.
    const rows = this.db
      .prepare("SELECT state, COUNT(*) AS n FROM payments GROUP BY state")
      .all() as { state: PaymentState; n: number }[];
    return Object.fromEntries(rows.map((r) => [r.state, r.n])) as Partial<
      Record<PaymentState, number>
    >;
  }
  close() {
    this.db.close();
  }
}

interface RefundRow {
  refund_id: string;
  payment_id: string;
  state: RefundState;
  amount: string;
  asset: string;
  payer: string;
  tx_hash: string | null;
  tx_xdr: string | null;
  created_at: number;
  updated_at: number;
}
function fromRow(r: RefundRow): RefundRecord {
  return {
    refundId: r.refund_id,
    paymentId: r.payment_id,
    state: r.state,
    amount: r.amount,
    asset: r.asset,
    payer: r.payer,
    ...(r.tx_hash ? { txHash: r.tx_hash } : {}),
    ...(r.tx_xdr ? { txXdr: r.tx_xdr } : {}),
    createdAt: r.created_at,
    updatedAt: r.updated_at,
  };
}
class SqliteRefundStore implements RefundStore {
  constructor(private readonly db: Database.Database) {}
  async insert(r: RefundRecord) {
    return (
      this.db
        .prepare(
          "INSERT OR IGNORE INTO refunds VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .run(
          r.refundId,
          r.paymentId,
          r.state,
          r.amount,
          r.asset,
          r.payer,
          r.txHash ?? null,
          r.txXdr ?? null,
          r.createdAt,
          r.updatedAt,
        ).changes === 1
    );
  }
  async get(id: string) {
    const row = this.db
      .prepare("SELECT * FROM refunds WHERE payment_id = ?")
      .get(id) as RefundRow | undefined;
    return row && fromRow(row);
  }
  async update(id: string, patch: Partial<RefundRecord>) {
    return this.db.transaction(() => {
      const row = this.db
        .prepare("SELECT * FROM refunds WHERE payment_id = ?")
        .get(id) as RefundRow | undefined;
      if (!row) throw new LedgerConflict(`Refund for ${id}: not found`);
      const next = { ...fromRow(row), ...patch, updatedAt: Date.now() };
      this.db
        .prepare(
          "UPDATE refunds SET state=?, tx_hash=?, tx_xdr=?, updated_at=? WHERE payment_id=?",
        )
        .run(next.state, next.txHash ?? null, next.txXdr ?? null, next.updatedAt, id);
      return next;
    })();
  }
  async sumSince(since: number) {
    const rows = this.db
      .prepare(
        "SELECT amount FROM refunds WHERE created_at > ? AND state != 'rejected'",
      )
      .all(since) as { amount: string }[];
    return rows.reduce((s, r) => s + BigInt(r.amount), 0n);
  }
  async list(state: RefundState | undefined, cursor: number, limit: number) {
    const rows = (
      state
        ? this.db
            .prepare(
              "SELECT * FROM refunds WHERE state = ? ORDER BY created_at, refund_id LIMIT ? OFFSET ?",
            )
            .all(state, limit + 1, cursor)
        : this.db
            .prepare(
              "SELECT * FROM refunds ORDER BY created_at, refund_id LIMIT ? OFFSET ?",
            )
            .all(limit + 1, cursor)
    ) as RefundRow[];
    return {
      items: rows.slice(0, limit).map(fromRow),
      next: rows.length > limit ? cursor + limit : undefined,
    };
  }
}

/** Inner transaction identity prevents fee-bump wrappers and base64 whitespace bypassing deduplication. */
export function paymentIdentity(
  payload: Pick<PaymentPayload, "accepted" | "payload">,
  now = Date.now(),
): {
  paymentId: string;
  expiresAt: number;
  maxLedger?: number;
  innerTxHash: string;
  auths: AuthCredential[];
} {
  const network = payload.accepted.network;
  if (network !== "stellar:testnet" && network !== "stellar:pubnet")
    throw new Error("Unsupported payment network");
  if (
    !Number.isFinite(payload.accepted.maxTimeoutSeconds) ||
    payload.accepted.maxTimeoutSeconds <= 0
  )
    throw new Error("Invalid payment timeout");
  if (typeof payload.payload.transaction !== "string")
    throw new Error("Missing Stellar transaction");
  const passphrase =
    network === "stellar:testnet" ? Networks.TESTNET : Networks.PUBLIC;
  const outer = TransactionBuilder.fromXDR(
    payload.payload.transaction.replace(/\s/g, ""),
    passphrase,
  );
  const tx =
    outer instanceof FeeBumpTransaction ? outer.innerTransaction : outer;
  let expiresAt = now + payload.accepted.maxTimeoutSeconds * 1000;
  if (tx.timeBounds && Number(tx.timeBounds.maxTime) > 0)
    expiresAt = Math.min(expiresAt, Number(tx.timeBounds.maxTime) * 1000);
  let maxLedger =
    tx.ledgerBounds && Number(tx.ledgerBounds.maxLedger) > 0
      ? Number(tx.ledgerBounds.maxLedger)
      : undefined;
  const auths: AuthCredential[] = [];
  for (const op of tx.toEnvelope().v1().tx().operations()) {
    if (op.body().switch().name !== "invokeHostFunction") continue;
    for (const auth of op.body().invokeHostFunctionOp().auth()) {
      if (auth.credentials().switch().name !== "sorobanCredentialsAddress")
        continue;
      const addrCreds = auth.credentials().address();
      const expiry = addrCreds.signatureExpirationLedger();
      maxLedger = Math.min(maxLedger ?? expiry, expiry);
      // #300: extract the payer address and auth nonce for chain reconciliation.
      const addrVal = addrCreds.address();
      const nonceVal = addrCreds.nonce();
      auths.push({
        address: addrVal.toString(),
        nonce: nonceVal.toString(),
        expirationLedger: expiry,
      });
    }
  }
  return {
    paymentId: createHash("sha256")
      .update(`${network}\n${tx.hash().toString("hex")}`)
      .digest("hex"),
    expiresAt,
    maxLedger,
    innerTxHash: tx.hash().toString("hex"),
    auths,
  };
}
