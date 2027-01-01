# The FreezeList: State and Move API

This document covers the `FreezeList` object, the state it holds, and the `sui::coin_regulation`
functions that change it. For how the state is enforced, see [`enforcement.md`](./enforcement.md).
For `SeizeAuth` and seizing, see [`seizing.md`](./seizing.md).

## 1. Why a sequenced system object

The deny list (`DenyList` v2, `0x403`) applies a change at the start of the next epoch. Its state
is read through per-epoch config, so a denied address can keep transacting for the rest of the
epoch in which it was denied.

The `FreezeList` is a shared system object at `0xcf` that consensus sequences like any other
shared object. Every user transaction is assigned a version of `0xcf` at sequencing, and execution
reads the `FreezeList` at that version. The consequences:

- A freeze or pause applies to every transaction sequenced after it, including a later
  transaction in the same consensus commit.
- Execution is deterministic: every node reads the same version for the same transaction.
- A transaction never sees its own `FreezeList` writes. Section 5 lists what follows from that.
- Writes to `0xcf` are serialized. Section 6 covers the limits on them.

## 2. State layout

All state is in dynamic fields directly on the `FreezeList`'s UID:

```move
public struct FreezeList has key { id: UID }

/// Missing means `T` is not paused and has no frozen addresses.
public struct CoinTypeKey<phantom T>() has copy, drop, store;
public struct CoinTypeState has store { paused: bool, num_frozen_addresses: u64 }

/// Exists iff the address is frozen for `T`.
public struct FrozenAddressKey<phantom T>(address) has copy, drop, store;
public struct FrozenAddressState has store {
    seize_auths: VecSet<ID>,
    frozen_epoch: u64,
    unfreeze_lock: UnfreezeLock,
}

public enum UnfreezeLock has copy, drop, store { None, UntilEpoch(u64), Permanent }
```

Design considerations:

- **Field IDs are pure functions of `T`, or of `T` and the address.** The Rust bindings in
  `sui_types::coin_regulation` derive a field ID from the key's struct tag and read it directly,
  with no traversal. `T` appears only in the key's type, since the keys are phantom in `T`. Type
  tags use defining IDs, as `Balance<T>` type tags do, so a coin type from an upgraded package maps
  to the same key.
- **Reads are bounded.** A transaction reads one `CoinTypeKey<T>` per touched coin type. It reads
  `FrozenAddressKey<T>(X)` fields only when `num_frozen_addresses > 0`. A transaction that touches
  only SUI reads nothing.
- **Every write takes `&mut FreezeList`** and bumps the root version. A cache keyed by the root
  version stays valid.
- **A missing `CoinTypeKey<T>` means "not regulated by the FreezeList".** `init` cannot take the
  shared `FreezeList`, so creating a regulated coin adds no state. The first freeze or pause of `T`
  adds `CoinTypeState`, and so does migration from the deny list.

## 3. ComplianceCap and the coin registry

Every way of making a coin regulated produces a `ComplianceCap<T>`, and every path goes through the
coin registry:

- **New coins:** `coin_registry::make_compliance_regulated` on the `CurrencyInitializer`. It aborts
  if the currency is already regulated. It does not check `enable_coin_regulation`: the function
  first exists on chain in the framework of the protocol version that sets the flag.
- **Existing coins:** `coin_registry::migrate_to_compliance_cap` converts the `DenyCapV2<T>`. See
  section 7.
- `make_regulated` and the `coin::create_regulated_currency*` constructors are deprecated. They
  still work.

Every cap-gated function takes `&mut ComplianceCap<T>`, so a frozen (immutable) cap cannot be used.
`ComplianceCap.allow_global_pause` gates `enable_global_pause` and `disable_global_pause`.

## 4. Lifecycle

```
                 freeze_address /
                 permanently_freeze_address
   not frozen  ----------------------------->  frozen (frozen_epoch = current epoch)
       ^                                         |    ^
       |                                         |    | destroy_seize_auth
       |  unfreeze_address: no SeizeAuths,       |    | (sets UntilEpoch(epoch + 1)
       |  lock is None or UntilEpoch(e) with     |    |  unless Permanent)
       |  e <= current epoch                     |    |
       +-----------------------------------------+    |
                                                 |    |
                                  issue_seize_auth    |
                                                 v    |
                                     SeizeAuth<T> outstanding
```

- `freeze_address` adds the key with `UnfreezeLock::None` and records `frozen_epoch`. It aborts if
  the address is already frozen.
- `permanently_freeze_address` sets `UnfreezeLock::Permanent`, freezing the address first if it is
  not frozen. A permanently frozen address is never unfrozen.
- `issue_seize_auth` requires the address to be frozen, records the new `SeizeAuth`'s ID in
  `seize_auths`, and copies `frozen_epoch` into the `SeizeAuth`.
- `destroy_seize_auth` removes the ID and sets `UnfreezeLock::UntilEpoch(epoch + 1)`, unless the
  lock is `Permanent`.
- `unfreeze_address` aborts while any `SeizeAuth` is outstanding, while the lock is `Permanent`, or
  before the `UntilEpoch` epoch. Otherwise it removes the key.
- `enable_global_pause` and `disable_global_pause` set `CoinTypeState.paused`.

Each function emits an event. [`seizing.md`](./seizing.md) section 5 explains why destroying a
`SeizeAuth` delays the unfreeze.

Design considerations:

- **Freezing and seizing are separate.** Freezing creates no object. The issuer can issue any
  number of `SeizeAuth`s for a frozen address, to itself or to others.
- **Unfreezing requires destroying every `SeizeAuth`.** So a live `SeizeAuth<T>` always names an
  address frozen for `T`. Signing relies on this: a `SeizeAuth` input for an address that is not
  frozen is an invariant violation (`AuthorityState::check_seize_auths_for_frozen_addresses`).
  `seize_auths` also lets the issuer find every outstanding `SeizeAuth`.

## 5. Same-transaction behavior

Execution reads the `FreezeList` at the version assigned to the transaction, so it never sees the
transaction's own writes:

- Freeze, then use, in one transaction passes.
- Unpause, then use, in one transaction fails.
- Unfreeze, then use, in one transaction fails. Only a seize lifts the freeze.

## 6. Limits on writes

- A transaction can newly freeze at most `MAX_FREEZES_PER_TRANSACTION` (8) addresses, counted in
  `TxContext` scratch space. Migration does not count against it.
- Each mutable use of `0xcf` as a transaction input is charged an extra 0.25 SUI
  (`mutable_system_object_input_charge_ids` in the protocol config).

Design consideration: **any transaction can take `&mut FreezeList`.** Only cap-gated functions
change it, but taking it mutably needs no cap. Every later transaction in the commit that touches a
non-SUI coin then waits for that transaction. The 0.25 SUI charge and congestion control bound
this, as they do for the forwarding address registry (`0xfa`), which every transaction also reads.

## 7. Migration from the deny list

`coin_registry::migrate_to_compliance_cap(currency, freeze_list, deny_list, cap, frozen_addresses,
ctx)` converts an existing regulated coin:

- The `DenyCapV2<T>` is unpacked, and its UID becomes the `ComplianceCap<T>`'s UID. The registry's
  recorded cap ID stays valid; effects show the object at that ID with a new type.
- `CoinTypeState.paused` is set from the deny list's next-epoch global pause.
- Each address in `frozen_addresses` that the deny list denies for the next epoch is frozen, with
  the migration epoch as its `frozen_epoch`.
- `T` is marked migrated in the deny list. From then on signing and execution ignore the deny list
  for `T`, and every `coin::deny_list_v2_*` function aborts for `T`.

Design considerations:

- **The deny list is ignored for `T` immediately and completely.** Any denied address that the
  issuer leaves out of `frozen_addresses` becomes unrestricted, unless the issuer freezes it in the
  same transaction. The function's doc carries this warning.
- **Migration reads the deny list's next-epoch values,** so a pending deny counts and a pending
  removal does not. An address whose denial ends at the next epoch is unrestricted at once.
- **About 500 addresses fit in one call.** An issuer with more pauses `T` first, migrates, freezes
  the rest, and then unpauses. An issuer whose cap does not allow global pause cannot do this, and
  the addresses past the first call are unrestricted until it freezes them.
- **The cap keeps its object ID,** so wallets and indexers that track the cap ID keep working.
