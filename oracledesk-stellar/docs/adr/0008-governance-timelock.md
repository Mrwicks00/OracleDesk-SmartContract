# ADR 0008: Governance timelock owns the admin role

## Status

Accepted.

## Context

ADR 0007 gives each contract a rotatable admin, but a single admin key is
still an instant, unilateral actor: it can set fees, move the resolver and
treasury wiring, pause markets, register agents and sweep the protocol's
share. Worse, the same key that decides *what* happens also decides *who*
holds the keys — nothing slows down a bad or compromised admin, and users get
no warning before a configuration change lands.

Putting a delay between proposal and execution is the standard mitigation: a
change becomes visible on-chain before it can take effect, so users can exit
and the canceller can stop a malicious operation.

## Decision

Add a `timelock` contract (`contracts/timelock`) and point the core contracts'
admin at it.

### Roles

The timelock separates powers, so no single key can both act and stop an
action:

- **admin** — the ultimate authority; may `set_roles`, `set_delay` and
  `set_default_delay` (decrease). Delays for existing operations cannot be
  shortened, and the global delay **cannot be increased** by the admin alone —
  that must be a scheduled self-call, so an operator cannot silently extend
  in-flight operations.
- **proposer** — calls `schedule`.
- **canceller** — calls `cancel`. Meant to be a watchdog, not the proposer.
- **executor** (optional) — calls `execute`; when unset, anyone may execute.
- **emergency** (optional) — may call `emergency` to bypass the delay for a
  small allow-list.

Roles are addresses, so each can independently be a multisig account
(ADR 0007).

### Scheduling and execution

`schedule(target, fn_name, args)` records
`Operation { proposer, target, fn_name, args, eta = now + delay,
expires = eta + EXECUTION_GRACE }` and emits `OperationScheduled`. The delay
is the larger of the global floor and any `(target, fn_name)` override.

`execute(id)` runs a due operation and emits `OperationExecuted`. The record
is removed **before** the call: a revert rolls storage back (the operation
stays pending), while success cannot be replayed. After `expires`
(`EXECUTION_GRACE` = 7 days past `eta`) the operation is dropped as
`OperationExpired`.

`cancel(id)` removes an operation, canceller only, and emits
`OperationCancelled`. `emergency(target, fn_name, args)` skips the delay for
`set_paused(true)` and `cancel_proposal` only — the calls that *reduce* risk —
and emits `EmergencyExecuted`.

Bounds: `MIN_DELAY = 1 day`, `MAX_DELAY = 30 days`,
`EXECUTION_GRACE = 7 days`.

### Wiring it in

`scripts/deploy-testnet.sh --timelock` (or `USE_TIMELOCK=1`) deploys the
timelock first and passes its address as `--admin` to `market-core`,
`resolver`, `treasury` and `reasoning-registry` in their constructors, so they
are timelock-governed from birth. Because turning on the delay makes the
script's own admin setup calls (wiring handshake, agent registration, agent
policies) timelocked, the flag is off by default; the script prints the
`schedule`/`execute` pair an operator must run, and the full procedure is in
this ADR. `scripts/wire-timelock.sh` moves an *existing* deployment to the
timelock through the two-step admin transfer instead.

Operators run admin actions through `scripts/governance/timelock-cli.ts` (see
`docs/governance-cli.md`): `propose` encodes the call from the target contract's
spec, simulates it as the timelock, checks the on-chain spec and auth tree, then
`schedule`s it as the proposer; `status` tracks `eta`/`expires`; `execute` runs
it after the delay (executor or anyone). The CLI writes reviewable proposal
records under `governance/proposals/<network>/` and refuses non-unit returns,
unsupported self-calls and spec drift. Multisig signer weights enforce the
thresholds on each role's `require_auth`.

### Resolver guardian: a separate role with a committee veto (#344)

The resolver's guardian acts (`cancel_proposal`, `guardian_void_market`,
`settle_dispute` for `Escalation::Guardian` markets) used to be gated by the
resolver **admin**. That made one key do two jobs with opposite latency
needs: configuration belongs behind this timelock, but a guardian must react
inside a dispute window that can be an hour long. The guardian is now its own
role:

- **Storage.** `DataKey::Guardian` holds a `GuardianRef`: either
  `Address(a)` or `Committee(id)`, a committee of the resolver's own registry
  (`create_committee`). The constructor takes `guardian: Address`;
  `scripts/deploy-testnet.sh` passes `GUARDIAN` (defaulting to the admin, with
  a loud warning).
- **Changes.** Only the two-step flow: `propose_guardian(new)` (admin),
  `accept_guardian(signers)` (the *new* guardian authenticates) and
  `cancel_guardian_transfer()` (admin), with the same 7-day expiry as
  `PendingAdmin`. With the timelock as admin, a guardian change is announced
  `MIN_DELAY` before it can be proposed, and the incoming guardian must still
  accept it.
- **Authentication.** An address guardian signs with `require_auth`. A
  committee guardian passes an explicit `signers` list of distinct current
  members, at least the committee threshold, each signing. The pre-#344
  entrypoints keep their signatures and work only for an address guardian;
  committees use `cancel_proposal_v2`, `guardian_void_market_v2` and
  `settle_dispute_v2`.
- **Per-market snapshot.** Every reveal path (`store_rule`,
  `store_scaled_rule`, `store_twap_rule`) writes
  `MarketGuardian(market_id)`, so a later guardian change only affects markets
  revealed afterwards; `market_guardian(market_id)` reports it. A trader can
  read, before trading, which guardian can void their market.
- **Large markets are delayed and vetoable.** `set_veto_config(Some(VetoConfig
  { committee_id, threshold_sets, delay_secs }))` makes a guardian act on a
  market with `sets_minted >= threshold_sets` a *scheduled* act
  (`PendingGuardianAct`, `GuardianActScheduled`) instead of an immediate one.
  Members of the veto committee (its epoch is pinned at scheduling) vote with
  `veto_guardian_act`; at the committee threshold the act is deleted
  (`GuardianActVetoed`). After `eta` anyone may call `execute_guardian_act`,
  which re-checks the reason (the feed may have recovered, the proposal may
  have changed) and either performs the act (`GuardianActExecuted`, plus the
  legacy `GuardianAction` for void and cancel) or drops it
  (`GuardianActDropped`). A dispute bond is refunded only on execution.
  Smaller markets, and every market while no veto config is set, keep the
  immediate path.
- **Bounded freeze.** While an act is pending, `finalize_signers` returns
  `DisputeWindowOpen` and `expire_dispute` returns `GuardianActPending`, and no
  second guardian act can be started. `delay_secs` is validated in
  `(0, MAX_GUARDIAN_DELAY]` (2 days), so the freeze is bounded. A cancel or
  `DisputeUpheld` void must be *scheduled* inside the dispute window and
  against the same proposal; it may then execute after the window closes.

`set_veto_config` is admin-only, so on a timelock-governed resolver every
change to it goes through `schedule`/`execute`. The contract does not tell a
tightening (lower threshold, longer delay) from a loosening: both are
timelocked when the admin is the timelock. What it does guarantee is that a
change never touches an act already in flight: a pending act keeps its `eta`,
veto committee and epoch, so neither a loosening nor clearing the config can
speed up or un-veto it. Operators who want a faster tightening path should
keep a short per-target delay for `set_veto_config` in this timelock
(`set_delay`) and reserve the longer floor for everything else.

**Migration default.** A resolver upgraded in place from before #344 has no
`Guardian` entry: the admin remains the guardian until `accept_guardian`
runs, and `guardian()` reports the admin. Markets revealed before the upgrade
have no `MarketGuardian` snapshot and follow the global guardian (so they move
to the new guardian when one is accepted). Once a guardian is set, the admin
is no longer accepted as guardian for any market that did not snapshot it.
No veto config is set by default, so every act stays immediate until the
admin opts in.

**Timelock emergency path.** `emergency` may still call `cancel_proposal`
on any target without delay, but the resolver now authenticates that call as
the market's guardian. It only works on a resolver whose guardian is the
timelock itself, and on a market above the veto threshold it is scheduled
like any other guardian act. Scoping the emergency allow-list by target is
#255.

## Consequences

- No single key can reconfigure a live market instantly; every change is
  announced `MIN_DELAY` or more before it lands.
- A watchdog (canceller) can veto a scheduled operation; the risk-reducing
  calls remain fast through `emergency`.
- The admin role is now the timelock, so the deployer EOA cannot act after
  handover. Operators must go through schedule/execute for every admin call,
  which is slower but auditable.
- The timelock itself has a two-step, expiring admin transfer like the other
  contracts, so controlling it can also be moved to a multisig.
- The resolver guardian (#344) is no longer the admin: it can stay hot enough
  to act inside a dispute window while configuration stays timelocked, and on
  large markets its acts wait for a delay during which a veto committee can
  block them.

## Formal model

The timelock is model-checked in
[`docs/formal/governance.tla`](../formal/README.md#governance-model): `eta`,
expiry, cancel-wins and the emergency allow-list hold. The model also documents
the residual trust in the timelock **admin** (finding G4): `set_roles`,
`set_delay` and lowering `set_default_delay` are instant, so one compromised
admin key can make itself proposer and canceller, move the watchdog out of the
way, and execute a configuration change after only the minimum delay
(`governance_single_key.cfg`, `model_trace_timelock_admin_set_roles_instant`).
With the timelock as its own admin and `execute` handling the `set_roles` /
`accept_admin` self-calls, no single key has instant power
(`governance_selfadmin.cfg`); today `execute` supports only `set_default_delay`,
so that handover cannot happen yet
(`model_trace_timelock_cannot_accept_its_own_admin`).
