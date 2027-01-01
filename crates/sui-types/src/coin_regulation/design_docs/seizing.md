# Seizing

This document covers `SeizeAuth`, the two kinds of seize, and the epoch delays on seizing and
unfreezing. It assumes the freeze rule in [`enforcement.md`](./enforcement.md) and the address
balance docs in `crates/sui-core/src/accumulators/design_docs/`.

## 1. SeizeAuth

```move
/// `key` only: it cannot be wrapped or stored, and only `coin_regulation` can move it.
public struct SeizeAuth<phantom T> has key {
    id: UID,
    frozen_address: address,
    frozen_epoch: u64,
}
```

The `ComplianceCap<T>` holder issues a `SeizeAuth<T>` for a frozen address with
`issue_seize_auth`. Its holder can then seize `T` from that address. `transfer_seize_auth` sends it
to an address.

A `SeizeAuth<T>` input is **usable** in a transaction when:

- the sender owns it, and
- the current epoch is later than its `frozen_epoch` (section 5).

A usable `SeizeAuth<T>` for `X` lifts `X`'s freeze for `T` in that transaction, at signing and in
execution. Splits from `X`'s balance stay bounded by the seize's reservation (section 3).

Design considerations:

- **Only the sender's `SeizeAuth` counts.** A sponsor's `SeizeAuth` authorizes nothing, and a
  frozen address may sponsor a seize from itself, since it pays only SUI gas.
- **A `SeizeAuth` counts only as an input object.** A `Receiving<SeizeAuth<T>>` authorizes nothing,
  since `sender_seize_auths` reads only input objects.
- **A `SeizeAuth` sent to an object's ID can never be used,** since no one can sign for that
  address and only `coin_regulation` could receive it. Its address then can never be unfrozen.
  This is accepted: the protocol cannot tell in advance whether a recipient address can use a
  `SeizeAuth`.
- **A `SeizeAuth` is address-owned.** Its owned-object lock keeps it available from signing to
  execution. A party `SeizeAuth` is a consensus input: an earlier transaction in the same commit
  can destroy or transfer it, or the seize can be cancelled. `check_certificate_input` would then
  reject the certified seize, and every validator treats that as fatal. The transaction fails
  before it runs in that case, so party support needs `check_certificate_input` and the ownership
  invariant to skip seize authorization for it. `sender_seize_auths` and
  `check_seize_auth_inputs` accept only an address-owned `SeizeAuth`.
- **`frozen_epoch` is copied into the `SeizeAuth`,** so the signing check reads the epoch from the
  input alone, without the `FreezeList`. The copy stays correct because an address cannot be
  unfrozen, and so refrozen, while a `SeizeAuth` for it exists.
- **A frozen address may hold its own `SeizeAuth`.** It can then use its own `T`. That is the
  issuer's choice.

### 1.1 One SeizeAuth per frozen address

`check_seize_auth_inputs` allows one `SeizeAuth` per frozen address in a transaction, whatever its
`T`. This keeps `SeizeAuths` and `AddressBalanceSeizes` keyed by address. To seize two coin types
from one address, an issuer uses two transactions. Keying them by address and `T` would lift the
limit.

### 1.2 Invariant: a live SeizeAuth names a frozen address

Unfreezing requires destroying every `SeizeAuth` for the address, so a live `SeizeAuth<T>` always
names an address frozen for `T`. `AuthorityState::check_seize_auths_for_frozen_addresses` checks
this when voting and treats a violation as an invariant violation. It runs after
`validate_owned_object_versions`: an old version of a destroyed `SeizeAuth` can outlive its freeze,
and a client can name that version.

## 2. The two kinds of seize

| | Address balance seize | Coin seize |
|---|---|---|
| Takes | `Balance<T>` from the frozen address's account | the frozen address's `Coin<T>` objects |
| Expressed as | a `WithdrawFrom::FrozenAddress` withdrawal | the coin as an input object |
| Scheduling | address-funds scheduler reservation | owned-object lock or consensus |

Both need a usable `SeizeAuth<T>` input, and both can appear in one transaction. A global pause of
`T` blocks both, since a `SeizeAuth` lifts only a freeze.

## 3. Address balance seizes

```rust
WithdrawFrom::FrozenAddress { seized_from: SuiAddress, seize_auth: ObjectID }
```

`seized_from` is in the transaction data because the address-funds scheduler computes
reservations from transaction data before inputs load. `seize_auth` names an input object, as
`SenderAllowance` does.

`check_seize_auth_inputs` runs in every input path: signing, certificate checks, and simulation.
A seize withdrawal requires that:

- the transaction declares no withdrawal other than seizes;
- there is at most one seize withdrawal per frozen address;
- the named `SeizeAuth` is an input object owned by the sender;
- its `T` is the withdrawal's `T`, and its `frozen_address` is `seized_from`;
- the current epoch is later than its `frozen_epoch`.

The reservation goes through the address-funds scheduler like any declared withdrawal.

In execution, `check_address_balance_seizes` fails the transaction with `AddressDeniedForCoin` if
the `Balance<T>` Splits from a `SeizeAuth`'s address exceed that address's seize reservation, or if
there are Splits and no seize. The bound covers the redeemed seize and runtime withdrawals from the
address's object account together. An unredeemed seize still holds its reservation.

Design consideration: **every Split from a frozen account goes through a reservation.** The
scheduler admitted only the reservation, so a Split beyond it was never checked against the
balance. A `SeizeAuth` alone does not let a transaction withdraw from a frozen object's account at
runtime. Section 5 relies on this.

## 4. Coin seizes

`check_objects` accepts a `Coin<T>` input that the sender does not own when the sender has a usable
`SeizeAuth<T>` for the coin's owner or for the coin's ID. The `SeizeAuth` stands in for the owner's
signature.

| Coin owner | Seizable by |
|---|---|
| `AddressOwner` | owner or ID |
| `ConsensusAddressOwner` (party) | owner or ID |
| `Shared` | ID only, since any sender can already use a shared coin |
| `Immutable` | not seizable |
| `ObjectOwner` | not an input |

The seizer may use a seized coin as if it owned it: split it, merge it, transfer it, or delete it.

Design considerations:

- **Address-owned coins keep their owned-object lock.** Two seizers that name the same coin version
  conflict, and one loses with `ObjectLockConflict`.
- **Party coins have no lock.** Two seizers can both be sequenced. A seize that runs after another
  transferred the coin out of consensus fails with `InputObjectDeleted`.
- **The frozen owner cannot use the coin.** Signing rejects the owner's transaction, so it never
  shares a commit with a seize.

## 5. Epoch delays

A `SeizeAuth` is usable only in an epoch after the freeze, and an address can be unfrozen only in
an epoch after its last `SeizeAuth` was destroyed:

```
epoch:  F                       F+1 ... D                     D+1 ...
        freeze_address(X)       seizes from X allowed         unfreeze_address(X) allowed
        issue_seize_auth(X)     ...
        (no seize yet)          destroy_seize_auth (last)
                                (no unfreeze yet)
```

Both delays exist for one reason: they keep two accounting paths from withdrawing from the same
account at the same time.

### 5.1 Two ways to withdraw from an account

| Path | Who uses it | Checked against | Sees unsettled |
|---|---|---|---|
| Address-funds scheduler | declared withdrawals, including seizes | settled balance | reservations only |
| Object funds check in execution | runtime withdrawals from an object's account | settled balance | runtime withdrawals only |

Normally an account uses one path. An address's account is withdrawn only through declared
withdrawals, and an object's account only at runtime. A seize from a frozen object's account is a
declared withdrawal from an object's account, so seizing is the one case that uses both paths on
one account. Neither path sees the other's unsettled withdrawals, so an overlap between them can
overdraw the account and fail settlement.

### 5.2 The freeze window

While `X` is frozen, every withdrawal from `X` is a seize. A runtime withdrawal from `X` fails the
freeze check, and in a seizing transaction it must fit in the seize's reservation (section 3). So
inside the freeze window only the scheduler path withdraws from `X`. The two delays keep the edges
of the window clear of the other path.

### 5.3 The seize delay

The danger is a runtime withdrawal from `X` sequenced before the freeze that has not settled when
a seize from `X` is scheduled:

```
Without the delay, epoch F:
  commit N:    runtime withdrawal of 80 from X   (object funds check: settled 100, ok)
  commit N:    freeze_address(X)
  commit N+1:  issue_seize_auth(X)
  commit N+2:  seize 100 from X                  (scheduler: settled balance may still be 100)
  settlement:  100 - 80 - 100 < 0                 (overdraw)
```

The scheduler does not see the unsettled runtime withdrawal, so it can admit the seize. Every
transaction of epoch `F` settles before epoch `F+1` starts, so a seize in `F+1` or later sees every
pre-freeze runtime withdrawal in the settled balance. After the freeze, no new runtime withdrawal
from `X` can succeed (section 5.2).

`check_seize_auth_inputs` and `sender_seize_auths` compare the current epoch with the `SeizeAuth`'s
`frozen_epoch`. Refreezing an address records a new `frozen_epoch`, and so restarts the delay.
Migration from the deny list records the migration epoch, so an address that the deny list denied
before migration also waits.

### 5.4 The unfreeze delay

The danger is a seize from `X` that has not settled when a runtime withdrawal from `X` runs after an
unfreeze:

```
Without the delay, epoch D:
  commit M:    seize 100 from X                  (scheduler reservation)
  commit M:    destroy_seize_auth, unfreeze_address(X)
  commit M:    runtime withdrawal of 80 from X   (object funds check: settled 100, ok)
  settlement:  100 - 100 - 80 < 0                 (overdraw)
```

The object funds check does not see the unsettled seize. `destroy_seize_auth` sets
`UnfreezeLock::UntilEpoch(epoch + 1)`, and `unfreeze_address` aborts before that epoch. A seize
needs a live `SeizeAuth`, and `unfreeze_address` needs every `SeizeAuth` destroyed, so the last
seize from `X` happens no later than the epoch of the last destroy. The seize therefore settles
before `X` can be unfrozen.

The delay starts at the destroy, not at the last seize, because Move does not see seizes. A seize
is a withdrawal or a coin input, not a `FreezeList` call. A destroy is a `FreezeList` call.

### 5.5 Design considerations

- **An epoch is a simple settlement bound.** Every transaction of an epoch has settled when the
  next epoch starts. A design that tracks settlement exactly, for example a seize that waits for
  the settlement of a known commit, could replace the epoch delays with shorter ones. It would need
  the scheduler and the object funds check to share state.
- **The delays apply to every frozen address and to coin seizes.** Only object accounts need them,
  but nothing in a transaction tells whether a frozen address is an object's account. A
  `SeizeAuth` is either usable in an epoch or not, for every kind of seize.
- **The cost is up to one epoch of waiting,** about 24 hours on mainnet: between a freeze and the
  first seize, and between the last `SeizeAuth` destroy and the unfreeze. The freeze itself takes
  effect at once.

## 6. Future work

- Seizing several coin types from one address in one transaction (section 1.1).
- Party-owned `SeizeAuth`s (section 1).
- Shorter seize and unfreeze delays from exact settlement ordering (section 5.5).
