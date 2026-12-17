/**
 * #343: per-payment leases over a `SharedStore` (replaces the old
 * payment-coordinator). A lease says which replica may move a payment through
 * `verifying -> settling -> settled -> delivered`; its fence is written to the
 * ledger with every transition, and the ledger refuses a lower fence. The
 * ledger is the only payment state: this module keeps no state of its own
 * beyond the lock and fence keys the store manages.
 *
 * Keys: `lock:pay:{paymentId}` and `fence:pay:{paymentId}` (see store.ts).
 */
import { hostname } from "node:os";
import type { Logger } from "pino";
import type { Lease, SharedStore } from "./store.js";
import { logger as defaultLogger } from "./logger.js";

export interface PaymentLease extends Lease {
  paymentId: string;
  /** Replica id written to the ledger as `owner`. */
  owner: string;
  /**
   * Set when a renewal fails (the token no longer matches, or the store is
   * unreachable). A lost lease must not start a settle.
   */
  lost: boolean;
}

export class LeaseLostError extends Error {
  override name = "LeaseLostError";
  constructor(readonly paymentId: string) {
    super(`Lease for payment ${paymentId} lost`);
  }
}

export interface PaymentLeasesOptions {
  /** Lease TTL (`X402_LOCK_TTL_MS`, default 30 000). Renewed every ttl/3. */
  ttlMs?: number;
  /** Replica id (`X402_INSTANCE_ID`, else the hostname). */
  owner?: string;
  /** Local clock used for `expiresAt` and `assertHeld`. */
  now?: () => number;
  logger?: Logger;
}

export function instanceId(env: NodeJS.ProcessEnv = process.env): string {
  return env.X402_INSTANCE_ID || hostname();
}

export const leaseKey = (paymentId: string) => `pay:${paymentId}`;
export const lockKey = (paymentId: string) => `lock:${leaseKey(paymentId)}`;
export const fenceKey = (paymentId: string) => `fence:${leaseKey(paymentId)}`;

export class PaymentLeases {
  readonly ttlMs: number;
  readonly owner: string;
  private readonly now: () => number;
  private readonly log: Logger;
  private readonly timers = new Map<PaymentLease, ReturnType<typeof setInterval>>();

  constructor(
    private readonly store: SharedStore,
    opts: PaymentLeasesOptions = {},
  ) {
    this.ttlMs = opts.ttlMs ?? 30_000;
    if (!Number.isFinite(this.ttlMs) || this.ttlMs < 3)
      throw new Error("Lease TTL must be at least 3 ms");
    this.owner = opts.owner ?? instanceId();
    this.now = opts.now ?? (() => Date.now());
    this.log = opts.logger ?? defaultLogger;
  }

  /** The lease, or `undefined` while another holder has it. */
  async acquire(paymentId: string): Promise<PaymentLease | undefined> {
    const started = this.now();
    const lease = await this.store.acquire(leaseKey(paymentId), this.ttlMs);
    if (!lease) return undefined;
    const held: PaymentLease = {
      key: lease.key,
      token: lease.token,
      fence: lease.fence,
      // Measured from before the request: never later than the store's view.
      expiresAt: started + this.ttlMs,
      paymentId,
      owner: this.owner,
      lost: false,
    };
    let renewing = false;
    const timer = setInterval(() => {
      if (renewing) return;
      renewing = true;
      void this.renew(held).finally(() => {
        renewing = false;
      });
    }, Math.max(1, Math.floor(this.ttlMs / 3)));
    timer.unref?.();
    this.timers.set(held, timer);
    return held;
  }

  /** One renewal with the lease's real token; flips `lost` on failure. */
  async renew(lease: PaymentLease): Promise<boolean> {
    if (lease.lost) return false;
    const started = this.now();
    let ok: boolean;
    try {
      ok = await this.store.renew(this.storeLease(lease), this.ttlMs);
    } catch (err) {
      this.log.warn({ err, paymentId: lease.paymentId }, "payment lease renewal failed");
      ok = false;
    }
    if (ok) lease.expiresAt = started + this.ttlMs;
    else this.markLost(lease);
    return ok;
  }

  /**
   * Throws `LeaseLostError` unless the lease is still believed held. Checked
   * synchronously before the settling CAS; the fenced CAS itself is what
   * stops a stale owner whose belief is wrong.
   */
  assertHeld(lease: PaymentLease): void {
    if (lease.lost || this.now() >= lease.expiresAt) {
      this.markLost(lease);
      throw new LeaseLostError(lease.paymentId);
    }
  }

  /** Stops renewal and deletes the lock if the token still matches. */
  async release(lease: PaymentLease): Promise<void> {
    this.stop(lease);
    if (lease.lost) return;
    lease.lost = true;
    try {
      await this.store.release(this.storeLease(lease));
    } catch (err) {
      // The lock then expires by TTL; the ledger state is unaffected.
      this.log.warn({ err, paymentId: lease.paymentId }, "payment lease release failed");
    }
  }

  /** True while any replica holds the payment's lease. */
  async isHeld(paymentId: string): Promise<boolean> {
    return (await this.store.get(lockKey(paymentId))) !== undefined;
  }

  /**
   * Stops every renewal without releasing: the locks then expire by TTL.
   * Used on shutdown after in-flight requests finished, and by tests to
   * simulate a crashed replica.
   */
  stopRenewals(): void {
    for (const lease of [...this.timers.keys()]) this.stop(lease);
  }

  private stop(lease: PaymentLease) {
    const timer = this.timers.get(lease);
    if (timer) clearInterval(timer);
    this.timers.delete(lease);
  }

  private markLost(lease: PaymentLease) {
    if (!lease.lost)
      this.log.warn({ paymentId: lease.paymentId, fence: lease.fence }, "payment lease lost");
    lease.lost = true;
    this.stop(lease);
  }

  /** A copy, so the store never rewrites `expiresAt` with its own clock. */
  private storeLease(lease: PaymentLease): Lease {
    return { key: lease.key, token: lease.token, fence: lease.fence, expiresAt: lease.expiresAt };
  }
}
