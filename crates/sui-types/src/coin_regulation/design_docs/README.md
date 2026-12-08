# Coin Regulation: Design Documentation

This directory documents **coin regulation**: protocol-level address freezing, global pauses, and
seizing for regulated coins. An issuer holds a `ComplianceCap<T>` for its coin type `T`. With it,
the issuer can freeze an address for `T`, pause all use of `T`, and authorize a holder to seize `T`
from a frozen address.

Coin regulation replaces the per-epoch deny list (`DenyList` v2) with the `FreezeList`, a shared
system object at `0xcf` that consensus sequences. A freeze takes effect for every transaction
sequenced after it, not at the next epoch.

If you are changing any of the code below, start here:

- `sui::coin_regulation` (`crates/sui-framework/packages/sui-framework/sources/coin_regulation.move`)
- `sui_types::coin_regulation` (`crates/sui-types/src/coin_regulation.rs`), the Rust bindings that
  signing and execution share
- `TransactionDataAPI::check_seize_auth_inputs` (`crates/sui-types/src/transaction.rs`)
- `AuthorityState::handle_coin_regulation_checks` (`crates/sui-core/src/authority.rs`)
- The adapter's `execution/coin_regulation.rs` and `Context::finish` in
  `sui-execution/latest/sui-adapter/src/static_programmable_transactions/`

## What's in this directory

| Doc | Topic |
|-----|-------|
| [`freeze_list.md`](./freeze_list.md) | The `FreezeList` object and its state, the Move API, `ComplianceCap`, the coin registry, migration from the deny list, and the limits on writes. |
| [`enforcement.md`](./enforcement.md) | How freezes and pauses are enforced: sequencing, the signing check, the execution check, the legacy deny list, and known limits. |
| [`seizing.md`](./seizing.md) | `SeizeAuth`, address balance seizes, coin seizes, and the epoch delays on seizing and unfreezing. |

## High-level architecture

```
  Issuer (holds ComplianceCap<T>)
      |
      | freeze_address / unfreeze_address / permanently_freeze_address
      | enable_global_pause / disable_global_pause
      | issue_seize_auth / destroy_seize_auth
      v
  +------------------------------------------------+
  | FreezeList (0xcf), shared, sequenced           |
  |   CoinTypeKey<T>      -> CoinTypeState         |
  |   FrozenAddressKey<T> -> FrozenAddressState    |
  +------------------------------------------------+
      |                                   |
      | latest version                    | version assigned by consensus
      v                                   v
  +------------------------+      +------------------------------+
  | Signing (vote)         |      | Execution (Context::finish)  |
  | handle_coin_regulation |      | balance tracking, then       |
  | _checks: rejects what  |      | coin_regulation::check and   |
  | the inputs prove       |      | check_address_balance_seizes |
  +------------------------+      +------------------------------+
                                     Execution is authoritative.

  SeizeAuth<T> holder
      |
      | WithdrawFrom::FrozenAddress withdrawal and/or the frozen address's Coin<T> inputs,
      | with the SeizeAuth as an input, in an epoch after the freeze
      v
  Signing and execution lift the frozen address's freeze for T in that transaction.
```

## Glossary

- **FreezeList (`0xcf`)**: the shared system object that holds all coin regulation state, as
  dynamic fields. Created at genesis or by the end-of-epoch `FreezeListCreate` transaction.
- **`ComplianceCap<T>`**: the capability that authorizes freezing, pausing, and issuing
  `SeizeAuth`s for `T`. A cap migrated from a `DenyCapV2<T>` keeps that cap's object ID.
- **Frozen address**: an address `X` with a `FrozenAddressKey<T>(X)` field. A transaction that
  involves `X` and touches `T` fails, unless a `SeizeAuth<T>` for `X` lifts the freeze.
- **Global pause**: `CoinTypeState.paused`. A transaction that touches `T` fails. Nothing lifts it.
- **Involved address**: an address that a transaction uses. See
  [`enforcement.md`](./enforcement.md) section 4.2 for the exact set.
- **Touched coin type**: a non-SUI `T` with a nonzero `Balance<T>` total before or after
  execution, or the type of a declared withdrawal.
- **`SeizeAuth<T>`**: an object that authorizes its owner to seize `T` from one frozen address.
- **Seize**: a `WithdrawFrom::FrozenAddress` withdrawal from a frozen address's balance, or the use
  of a frozen address's `Coin<T>` as an input by a `SeizeAuth` holder.
- **Freeze epoch (`frozen_epoch`)**: the epoch in which an address was frozen. Seizing requires a
  later epoch.
- **Unfreeze lock (`UnfreezeLock`)**: `None`, `UntilEpoch(e)`, or `Permanent`. Destroying a
  `SeizeAuth` sets `UntilEpoch(current + 1)`.

## Conventions used in these docs

- Code references use symbol names such as `module::function` or `Type::method`. The code is the
  source of truth, and the docs follow it.
- Diagrams are ASCII.
- "Section N.M" references are within one doc. References to another doc name its file.
- The accumulator docs in `crates/sui-core/src/accumulators/design_docs/` describe address
  balances, the address-funds scheduler, and object funds checks. These docs assume them.
