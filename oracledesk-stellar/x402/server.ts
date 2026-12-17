import "dotenv/config";
import { pathToFileURL } from "node:url";
import { rpc } from "@stellar/stellar-sdk";
import {
  MemoryPaymentLedger,
  SqlitePaymentLedger,
  type PaymentLedger,
} from "./payment-ledger.js";
import { createStore, RedisStore, type SharedStore } from "./store.js";
import { PaymentLeases, instanceId } from "./payment-leases.js";
import { assertRedisDurable, RedisPaymentLedger } from "./redis-payment-ledger.js";
import {
  createTraceApi,
  MapTraceRepository,
  type TraceListRepository,
  type TraceRecord,
  type TraceRepository,
} from "./trace-api.js";
import { createRegistryTraceRepository, type RegistryTraceRepository } from "./registry-trace-repository.js";
import { logger } from "./logger.js";
import { createMetrics, startMetricsServer } from "./metrics.js";
import { receiptSignerFromEnv } from "./receipt-keys.js";
import {
  RefundExecutor,
  refundPolicyFromEnv,
  sweepRefunds,
} from "./refunds.js";

/** Soroban RPC for a payment network; always chosen from the entry's network. */
function rpcUrlFor(network: string): string {
  return network === "stellar:testnet"
    ? (process.env.STELLAR_TESTNET_RPC_URL ??
        "https://soroban-testnet.stellar.org")
    : (process.env.STELLAR_MAINNET_RPC_URL ?? "https://soroban.stellar.org");
}

interface BuiltRepository {
  repository: TraceRepository;
  listRepository?: TraceListRepository;
  registryRepository?: RegistryTraceRepository;
}

export async function buildRepository(
  env = process.env,
  createRegistry = createRegistryTraceRepository,
): Promise<BuiltRepository> {
  const contractId = env.REASONING_REGISTRY_CONTRACT_ID;
  if (contractId) {
    logger.info(
      { event: "x402_repository", source: "reasoning-registry", contractId, listing: true },
      "reading traces from reasoning-registry",
    );
    const repository = await createRegistry({
      contractId,
      rpcUrl:
        env.STELLAR_RPC_URL ?? "https://soroban-testnet.stellar.org",
      networkPassphrase:
        env.STELLAR_NETWORK_PASSPHRASE ??
        "Test SDF Network ; September 2015",
    });
    return { repository, listRepository: repository, registryRepository: repository };
  }
  logger.warn(
    { event: "x402_repository", source: "TRACE_RECORDS_JSON", listing: false },
    "REASONING_REGISTRY_CONTRACT_ID not set; falling back to TRACE_RECORDS_JSON",
  );
  const records = JSON.parse(
    env.TRACE_RECORDS_JSON ?? "[]",
  ) as TraceRecord[];
  return {
    repository: new MapTraceRepository(
      new Map(records.map((record) => [record.traceId, record])),
    ),
  };
}

export type StoreKind = "memory" | "sqlite" | "redis";

/**
 * #343: `X402_STORE` picks the payment ledger (default `sqlite`).
 * `X402_LEDGER` is a deprecated alias, used only when `X402_STORE` is unset.
 */
export function storeKindFromEnv(
  env: NodeJS.ProcessEnv = process.env,
  warn: (msg: string) => void = (msg) => logger.warn({ event: "x402_config_deprecated" }, msg),
): StoreKind {
  const legacy = env.X402_LEDGER;
  if (legacy !== undefined)
    warn(
      env.X402_STORE === undefined
        ? "X402_LEDGER is deprecated; use X402_STORE"
        : "X402_LEDGER is deprecated and ignored because X402_STORE is set",
    );
  const kind = env.X402_STORE ?? legacy ?? "sqlite";
  if (kind !== "memory" && kind !== "sqlite" && kind !== "redis")
    throw new Error("X402_STORE must be memory, sqlite or redis");
  return kind;
}

export interface BuiltLedger {
  kind: StoreKind;
  store: SharedStore;
  ledger: PaymentLedger;
  leases: PaymentLeases;
  /** Closes the ledger, then the store (which owns the Redis connection). */
  close(): Promise<void>;
}

/**
 * Builds the store, the ledger it selects and the payment leases.
 * `memory`/`sqlite` are single-instance: leases live in this process.
 * `redis` shares the ledger and the leases across replicas and refuses a
 * Redis without AOF unless `X402_ALLOW_VOLATILE_REDIS=1`.
 */
export async function buildLedger(env: NodeJS.ProcessEnv = process.env): Promise<BuiltLedger> {
  const kind = storeKindFromEnv(env);
  const store = await createStore(kind, env.REDIS_URL);
  let ledger: PaymentLedger;
  try {
    if (kind === "redis") {
      const client = (store as RedisStore).client;
      await assertRedisDurable(client, env.X402_ALLOW_VOLATILE_REDIS === "1");
      ledger = new RedisPaymentLedger(client, {
        retentionMs: Number(env.X402_LEDGER_RETENTION_DAYS ?? 30) * 86_400_000,
        maxRecordBytes: Number(env.X402_REDIS_MAX_RECORD_BYTES ?? 1024 * 1024),
      });
    } else if (kind === "memory") ledger = new MemoryPaymentLedger();
    else ledger = new SqlitePaymentLedger(env.X402_LEDGER_PATH ?? "./.x402-ledger.sqlite");
  } catch (error) {
    await store.close();
    throw error;
  }
  const leases = new PaymentLeases(store, {
    ttlMs: Number(env.X402_LOCK_TTL_MS ?? 30_000),
    owner: instanceId(env),
    logger,
  });
  return {
    kind,
    store,
    ledger,
    leases,
    async close() {
      leases.stopRenewals();
      ledger.close();
      await store.close();
    },
  };
}

async function main() {
  const built0 = await buildLedger();
  const { ledger, leases } = built0;
  logger.info(
    { event: "x402_store", store: built0.kind, instance: leases.owner, leaseTtlMs: leases.ttlMs },
    "x402 payment ledger ready",
  );
  // Refunds (#279): settled-but-undelivered payments past the redelivery
  // window are refunded from a dedicated account. Fail fast on a missing key.
  const refundPolicy = refundPolicyFromEnv(process.env);
  const refundsEnabled = process.env.X402_REFUNDS_ENABLED === "1";
  if (refundsEnabled && !process.env.X402_REFUND_SECRET) {
    await built0.close();
    throw new Error("X402_REFUNDS_ENABLED=1 requires X402_REFUND_SECRET");
  }
  const refundExecutor = refundsEnabled
    ? new RefundExecutor({
        ledger,
        policy: refundPolicy,
        secret: process.env.X402_REFUND_SECRET!,
        rpcFor: (network) => new rpc.Server(rpcUrlFor(network), { timeout: 10 }),
      })
    : undefined;
  // #300: no longer clobber in-flight payments at startup. Reconciliation
  // is age-based and only touches entries older than the settlement bound.
  const reconcileMs = Number(process.env.X402_RECONCILE_MS ?? 30_000);
  const reconcileBatch = Number(process.env.X402_RECONCILE_BATCH ?? 50);
  const settleBound = Number(
    (process.env.X402_MAX_TIMEOUT_SECONDS ?? 60) as number,
  ) * 1000 + Number(process.env.X402_FACILITATOR_TIMEOUT_MS ?? 5000);
  let reconcileTimer: ReturnType<typeof setInterval> | undefined;
  // Select settling entries older than the bound and mark them indeterminate
  // (the reconciler then decides their fate from chain state). Live requests
  // owned by another replica are never touched: a held lease skips the row.
  const reconcile = () =>
    ledger.reconcileStuck(settleBound, { isLeaseHeld: (id) => leases.isHeld(id) }).then((n) => {
      if (n > 0)
        logger.warn(
          { event: "x402_reconciled", count: n },
          "reconciled stuck payments",
        );
    }).catch((err) =>
      logger.error({ event: "x402_reconcile_failed", err }, "reconciliation error"),
    );
  void reconcile();
  reconcileTimer = setInterval(reconcile, reconcileMs);
  // #330: fails startup when receipts are configured (or required) but the
  // key set is missing or invalid; payments are never settled unreceipted.
  let receiptSigner;
  try {
    receiptSigner = await receiptSignerFromEnv();
  } catch (error) {
    if (reconcileTimer) clearInterval(reconcileTimer);
    await built0.close();
    throw error;
  }
  const built = await buildRepository();
  const networks = [
    ...(process.env.TESTNET_SERVER_STELLAR_ADDRESS &&
    process.env.TESTNET_FACILITATOR_URL
      ? [
          {
            network: "stellar:testnet" as const,
            payTo: process.env.TESTNET_SERVER_STELLAR_ADDRESS,
            facilitatorUrl: process.env.TESTNET_FACILITATOR_URL,
            facilitatorApiKey: process.env.TESTNET_FACILITATOR_API_KEY,
          },
        ]
      : []),
    ...(process.env.MAINNET_SERVER_STELLAR_ADDRESS &&
    process.env.MAINNET_FACILITATOR_URL
      ? [
          {
            network: "stellar:pubnet" as const,
            payTo: process.env.MAINNET_SERVER_STELLAR_ADDRESS,
            facilitatorUrl: process.env.MAINNET_FACILITATOR_URL,
            facilitatorApiKey: process.env.MAINNET_FACILITATOR_API_KEY,
          },
        ]
      : []),
  ];
  const metrics = createMetrics({
    networks: networks.map((n) => n.network),
    countByState: () => ledger.countByState(),
    defaultMetrics: true,
  });
  const paymentsDisabled = process.env.PAYMENTS_DISABLED === "1";
  const app = createTraceApi({
    logger,
    metrics,
    receiptSigner,
    ledger,
    leases,
    redeliveryWindowSecs: refundPolicy.redeliveryWindowMs / 1000,
    ledgerSequence: async (network) => {
      return (
        await new rpc.Server(rpcUrlFor(network), { timeout: 5 }).getLatestLedger()
      ).sequence;
    },
    adminToken: process.env.X402_ADMIN_TOKEN,
    requireAllNetworks: process.env.X402_REQUIRE_ALL_NETWORKS !== "false",
    traceLoadTimeoutMs: Number(process.env.X402_TRACE_LOAD_TIMEOUT_MS ?? 10000),
    maxTimeoutSeconds: Number(process.env.X402_MAX_TIMEOUT_SECONDS ?? 60),
    facilitatorTimeoutMs: Number(
      process.env.X402_FACILITATOR_TIMEOUT_MS ?? 5000,
    ),
    ...built,
    paymentsDisabled,
    ipfsGateway: process.env.IPFS_GATEWAY_URL ?? "https://ipfs.io/ipfs",
    price: process.env.TRACE_PRICE_USDC ?? "0.01",
    networks,
  });

  try {
    await app.locals.ready;
  } catch (error) {
    if (reconcileTimer) clearInterval(reconcileTimer);
    await built0.close();
    throw error;
  }
  logger.info(
    {
      event: "x402_networks",
      networks: app.locals.networks,
      receipts: receiptSigner ? receiptSigner.kid : null,
    },
    "x402 networks ready",
  );
  const port = Number(process.env.PORT ?? 3001);
  const onListen = () => {
    logger.info({ event: "x402_listening", port }, "x402 trace API listening");
  };
  const server = paymentsDisabled
    ? app.listen(port, "127.0.0.1", onListen)
    : app.listen(port, onListen);
  let sweeping = false;
  const sweeper = refundExecutor
    ? setInterval(() => {
        if (sweeping) return;
        sweeping = true;
        sweepRefunds(ledger, refundExecutor, refundPolicy, {
          batch: Number(process.env.X402_REFUND_BATCH ?? 10),
        })
          .catch((error) =>
            console.error(JSON.stringify({ event: "x402_refund_sweep_failed", error: String(error) })),
          )
          .finally(() => {
            sweeping = false;
          });
      }, Number(process.env.X402_REFUND_SWEEP_MS ?? 60_000))
    : undefined;
  // Separate listener: /metrics is never exposed on the public API port.
  const metricsPort = process.env.METRICS_PORT
    ? Number(process.env.METRICS_PORT)
    : undefined;
  const metricsServer =
    metricsPort !== undefined ? startMetricsServer(metricsPort, metrics) : undefined;
  if (metricsServer)
    logger.info({ event: "x402_metrics_listening", port: metricsPort }, "metrics listening");
  for (const signal of ["SIGINT", "SIGTERM"] as const)
    process.once(signal, () => {
      // Stop the sweeper before the ledger it writes to is closed.
      if (sweeper) clearInterval(sweeper);
      if (reconcileTimer) clearInterval(reconcileTimer);
      metricsServer?.close();
      // In-flight requests release their leases before close() calls back.
      server.close(() => {
        void built0.close().catch((err) =>
          logger.error({ err }, "x402 store close failed"),
        );
      });
    });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((err) => {
    logger.fatal({ err }, "x402 startup failed");
    process.exit(1);
  });
}
