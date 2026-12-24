# Enforcing Freezes and Pauses

This document covers how signing and execution enforce the `FreezeList`. For the state itself, see
[`freeze_list.md`](./freeze_list.md). For how a `SeizeAuth` lifts a freeze, see
[`seizing.md`](./seizing.md).

## 1. The rule

A transaction fails if:

- it touches a coin type `T` that is globally paused, or
- it touches `T`, an involved address `X` is frozen for `T`, and no usable `SeizeAuth<T>` for `X`
  lifts the freeze.

Execution checks the pause for every touched type before it checks any frozen address. SUI is
never regulated. Packages and system objects (`ObjectID::is_system_object`) are never involved
addresses, so freezing `0x2`, `0x6`, or a package blocks nothing.

Failures reuse the deny list's error kinds: `AddressDeniedForCoin` and `CoinTypeGlobalPause`, as
`ExecutionErrorKind`s in execution and as `UserInputError`s at signing. Coin regulation adds no
on-wire error variant for these.

Design considerations:

- **"Involved means blocked."** If a frozen address takes part in a transaction in any way and the
  transaction touches `T` anywhere, the transaction fails. The rule does not try to decide whether
  the frozen address's `T` moved. A rule based on who owns which `T` would need ownership-tree
  semantics; that is deferred.
- **Unused inputs count.** An input that names a frozen address denies the transaction even if no
  command uses it. Execution walks every input at load, and signing checks every input.
- **Freezing an object ID blocks every use of that object with `T`.** A shared object that holds
  `Balance<T>` inline, such as a pool, then rejects every transaction that loads it, including
  transactions for its other coin types, since loading it touches `T`. `permanently_freeze_address`
  makes that permanent. A global pause of `T` has the same effect on such an object.

## 2. Sequencing

When `enable_coin_regulation` is set, `0xcf` is an implicitly read system object, like the
accumulator root and the clock (`IMPLICITLY_READ_SYSTEM_OBJECTS`). Consensus assigns each
transaction a version of `0xcf`, after any mutable use earlier in the same commit. Execution reads
`FreezeList` fields bounded by that version.

Effects record `0xcf` as an unchanged consensus object when execution reads it, which happens when
the transaction touches a non-SUI type. On replay from effects, a transaction that did not read
`0xcf` gets no version, and the check is skipped. That is correct, because the original execution
touched no regulated type.

## 3. Signing

`AuthorityState::handle_coin_regulation_checks` runs during transaction voting. It reads the
latest `FreezeList`, not a sequenced version, and rejects what the transaction's inputs prove:

- **Coin types:** top-level `Coin<T>` input objects, receiving objects that are coins, and the
  types of declared withdrawals, including allowances.
- **Addresses:** the sender, the gas owner, each withdrawal's funder, and each input object's ID
  and owners (`Owner::owner_addresses`), minus packages and system objects.
- **Read limit:** if (types with frozen addresses) x (addresses) reaches
  `max_freeze_list_address_reads`, the transaction is rejected with `SizeLimitExceeded`.

Design considerations:

- **Execution is authoritative.** The signing check is a filter that rejects transactions that
  would fail anyway. It reads the latest state, so a transaction signed before a freeze still
  fails in execution if it is sequenced after the freeze.
- **Signing does not walk input objects for `Balance<T>`.** Finding a `Balance<T>` inside an
  arbitrary object needs its layout and linkage. A transaction that moves `T` only inside other
  objects passes signing and fails in execution.
- **Signing can be stricter than execution.** It rejects a frozen pair proven by a zero-value
  coin, an unreceived receiving coin, or a frozen secondary gas coin. Execution counts only nonzero
  balances and the objects it loads. This was accepted to keep the signing check simple.

## 4. Execution

### 4.1 Where the check runs

`Context::finish` in the adapter's `static_programmable_transactions` runs the check after the PTB,
when `enable_coin_regulation` is set:

1. `balance_tracking::finish` computes `BalanceTracking`: per-object `Balance<T>` totals before and
   after execution, and the involved addresses.
2. `coin_regulation::check_address_balance_seizes` bounds the Splits from each seized address (see
   [`seizing.md`](./seizing.md) section 3).
3. `coin_regulation::check` applies the rule in section 1.

A failure is a PTB execution error: the transaction aborts, its writes are discarded, and gas is
charged. No coin regulation state lives in `TemporaryStore`.

### 4.2 Touched types and involved addresses

Balance tracking walks the BCS bytes of every object the transaction loads or writes and sums
`Balance<T>` per enclosing object and type. Raw accumulator Splits count toward "before" and Merges
toward "after", so a withdraw-and-redeposit is seen.

- **Touched types:** non-SUI types with a nonzero total before or after, plus the type of every
  declared withdrawal, redeemed or not.
- **Involved addresses:** the sender, the sponsor, each declared withdrawal's funder and allowance
  ID, every input object and its owners at the start of the transaction (every member of a party),
  loaded runtime objects (dynamic field children and received objects), contained UIDs, generated
  and deleted IDs, written objects and their owners, and accumulator event addresses. Packages and
  system objects are removed.

### 4.3 Gas and limits

The `FreezeList` reads are not charged for gas. They grow with (touched types with frozen
addresses) x (involved addresses), so `max_freeze_list_address_reads` (10,000 in protocol 145)
caps them. The limit is checked before any per-address read. Exceeding it fails with
`MEMORY_LIMIT_EXCEEDED`, sub status `FREEZE_LIST_ADDRESS_READ_LIMIT_EXCEEDED`.

Charging for the reads is an open question. A charge on the UIDs and balances a transaction
touches does not bound the reads, since they also scale with the number of touched types.

## 5. The legacy deny list

A coin type with a `CoinTypeKey<T>` is regulated only by the `FreezeList`. Signing drops such types
from the deny list checks, reading the latest `FreezeList`. Execution drops them reading the
assigned version. As a result, execution loads `0xcf` for any transaction that touches a non-SUI
type, regulated or not.

## 6. Simulation

Dry runs, dev inspect, and simulation read the latest `FreezeList`. They also run
`check_seize_auth_inputs`, since nothing in Move authorizes a seize and so no input path may skip
it.

## 7. Known limits

- **`T` that execution does not load is not seen.** `T` inside an unloaded dynamic field, a `Bag`
  or `Table`, a child object, an object's account, or a pending receive moves with its parent
  object without being tracked. An issuer freezes the parent object's ID, and for a `Bag` or
  `Table`, its UID.
- **Signing can pass a transaction that execution rejects** (section 3), so a denied transaction
  may still be sequenced and charged gas.
