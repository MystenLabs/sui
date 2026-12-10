# Post-quantum block witnesses: proof of concept goal, gaps and plan

Branch `andll/pq-witness-poc`, from `main` at `d4ed3c969c`. The PR shows all three parts of
`docs/pq-newest-signature-plan.md`: one ML-DSA-65 signature per block (the *witness*), a Merkle
tree of checkpoints, and a Merkle tree of consensus commits. It is split into smaller PRs later and
is not tied to #28868 yet.

Reviewers: the Goal section states what the PR must do when it is done. The Gaps section lists
what is still missing, with code locations. Check the code against both.

## Goal

With the protocol flag `consensus_pq_block_witnesses` on and an ML-DSA-65 Protocol-role key
registered for every validator, validators run consensus whose safety does not depend on
Ed25519, and every consensus function works.

andll extended the goal on 2026-12-09: "implement gaps with checkpoint generation so that it is
possible to use pq signatures alone w/o eddsa (we can keep and verify eddsa signature along but
should be able to have whoever uses checkpoint certificates to rely only on pq if eddsa is
exposed) (also restartibility concern similar to consensus)". Checkpoint certificates use BLS,
not Ed25519, so the branch reads this as: a node that takes checkpoints from peers does not
depend on BLS or Ed25519, and the checkpoint tree survives restarts (G7, G8).

Threat model:

- The adversary can forge any Ed25519 signature. This covers block signatures (protocol keys)
  and TLS peer identities (network keys). For G7 and G8 it can also forge any BLS signature,
  which covers checkpoint certificates.
- The adversary cannot forge ML-DSA-65 signatures.
- Byzantine validators hold less than one third of the stake, as today.

"Safety does not depend on Ed25519" means that whatever Ed25519 signatures the adversary
produces, no honest validator accepts a block that its author did not sign with ML-DSA-65, and
no honest validator accepts a commit that a quorum did not certify with ML-DSA-65. Forged peer
identities may still slow a validator down, as a Byzantine peer can today.

### Acceptance criteria

- **G1 Block acceptance.** A validator accepts a block from a peer into its DAG only on one of
  these grounds:
  - The block carries a witness that verifies under its author's registered key and signs the
    block's digest. This applies to `send_block`, the subscription stream, block sync
    (`fetch_blocks`), and the fetch of the validator's own last block (`fetch_latest_blocks`).
  - A commit that commit sync certified under G2 lists the block's reference.

  A validator checked the blocks it proposed and the blocks it reads back from its own store
  before it stored them. No path accepts a block on its Ed25519 signature, and a block of an
  authority without a registered key is always rejected (D1). The constant
  `REQUIRE_PQ_BLOCK_SIGNATURE` in `block_witness.rs` (true) turns this on: the witness is
  required, and the Ed25519 signature is optional. A block may omit it, and a signature that is
  present must verify (D4). A missing or invalid witness rejects only that copy of
  the block. The validator does not record the block reference as invalid, so it accepts the
  same block with a valid witness from another peer.
- **G2 Commit sync.** A validator accepts a fetched commit only when a commit certificate covers
  it, or covers a later commit of the same response whose digest chain links back to it. A
  certificate holds witnesses from a quorum of stake and the commit's Merkle path in each
  witness's tree. Commit votes in blocks do not decide. Commit sync adds no other block to the
  DAG or to the transaction vote tracker.
- **G3 Other input from peers.** Every other input that a validator takes from peers either comes
  from blocks accepted under G1 (the DAG, commit votes, transaction votes, leader scores), or
  affects only liveness (round prober results, excluded ancestors, commit lag hints, peer
  identity).
- **G4 Functions that work with the flag on:**
  - proposal and broadcast;
  - block sync, for a validator that is behind by less than the commit sync lag threshold;
  - commit sync, for a validator that is further behind;
  - restart, after witnesses were pruned;
  - restart after the consensus DB is lost;
  - a validator restored from a formal snapshot, which signs and verifies witnesses in the
    restored epoch;
  - epoch change;
  - garbage collection and witness pruning, which keep the witness table bounded across
    restarts.
- **G5 Restart cost.** Rebuilding the commit tree does not read commit values. On a mainnet-sized
  epoch (about one million commits) it adds at most a few seconds to startup.
- **G6 Tests.** Tests show G1 to G8. The Gaps section lists them.
- **G7 Checkpoint certificates.** A node that takes checkpoints from peers in state sync, a
  fullnode or a validator that is behind, inserts a checkpoint of an epoch with post-quantum
  keys only when a post-quantum certificate covers it. A certificate holds the witnesses of
  validators with a quorum of stake whose checkpoint trees hold the checkpoint's leaf, and the
  path of the leaf in each tree. It covers its own checkpoint, and through the chain of
  `previous_digest` the earlier checkpoints of its epoch. The BLS certificate is still verified.
  The constant `REQUIRE_PQ_CHECKPOINT_CERTIFICATES` in `checkpoint_pq_certificate.rs` (true)
  turns this on.
  - The keys of epoch e + 1 come from the certificate of the last checkpoint of epoch e, whose
    leaf binds them (D5). A reader therefore goes from one epoch to the next without BLS. In the
    first epoch with keys, a node takes them from its own epoch start state (N7).
  - A validator needs no certificate for the checkpoints that it builds. Forged BLS signatures
    do not change its aggregation: a checkpoint signature counts only for the author of the
    block that carries it (`sender_authority`), and the witness authenticates the author.
- **G8 Checkpoint functions that work with the flag on:**
  - one kept certificate per epoch, the certificate of its last checkpoint, and the certificate
    of any checkpoint built on request from the newest witnesses and Merkle paths (D6);
  - a restart, which rebuilds the checkpoint tree from a table of leaves (40 bytes per
    checkpoint) and keeps the leaves, the kept certificates and the committees;
  - the end of an epoch: a validator keeps consensus running for up to 30 seconds, until it
    stores the certificate of the last checkpoint. A node that ends the epoch without it fetches
    it from peers;
  - pinned checkpoints in state sync, whose released checkpoints go into the tree;
  - snapshot restore, whose epoch start state holds the keys (item 4);
  - a fullnode that syncs from genesis, across the first epoch with keys and the epochs after;
  - fork recovery, which clears the leaves with the locally computed checkpoints.

### Non-goals of this proof of concept

- **N1** The Ed25519 signature stays in the block format, and proposers still sign it. Validators
  verify it when a block has one, accept a block without it, and never accept a block on it
  alone (D4). Removing the field changes the block format (plan unit 8).
- **N2** TLS network keys still identify peers. Under G1 to G3 a forged identity affects only
  liveness.
- **N3** Observers, and fullnodes that sync consensus through observers, still verify blocks by
  Ed25519 and certify commits by votes. With the flag on, validators sync no blocks or commits
  from observer peers (gap 12), so observers cannot change what validators accept. A Byzantine
  validator can still stall observers with blocks that have no Ed25519 signature (D4).
- **N4** Readers of checkpoints outside state sync (the gRPC and JSON-RPC APIs, SDKs, indexers
  and light clients) get no post-quantum certificates yet. They would call
  `PqCheckpointCertificate::verify`. The BLS certificate stays in `CertifiedCheckpointSummary`.
- **N5** User transaction signatures are unrelated.
- **N6** Size, bandwidth and CPU work beyond what G5 needs is left for later PRs.
- **N7** The first epoch with keys has no post-quantum link to the epoch before it: the keys
  come from checkpoints that only BLS certifies. A node that syncs that boundary after BLS is
  broken needs a trusted checkpoint at or after it, as `pinned_checkpoints` in the state sync
  config gives. A pinned checkpoint stands in for a certificate.

### Decisions for andll

- **D1 Authorities without a registered key while the flag is on.** andll decided (b): with
  `REQUIRE_PQ_BLOCK_SIGNATURE`, the branch must work without Ed25519, so validators reject every
  block of an authority without a key. Commit sync between validators certifies commits only
  with PQ certificates, even when keyed stake is below a quorum. Consensus halts when the stake
  without keys plus the stake of faulty authorities exceeds one third. The gauge
  `pq_stake_without_keys` and an error log at start report that stake. The rollout is a later
  item: how every validator registers a key before the flag turns on, and what happens to a
  validator that does not. Options that were considered:
  - (a) Accept blocks of authorities without keys on Ed25519. Safety without Ed25519 then needs
    the stake without keys plus the Byzantine stake to stay below one third. The branch did this
    before andll's decision.
  - (b) Reject blocks of authorities without keys. Implemented.
  - (c) Require witnesses only when every authority has a key. One validator without a key then
    turns the protection off for the whole epoch.
- **D2 Commit tree persistence (G5).** Implemented as (a). Correctness does not need it. The
  tree's leaves are commit digests, which the `commits` table already stores, and the trackers
  are rebuilt from the witnesses of recovered blocks (pruning keeps each author's last block).
  The restart cost does need it: before (a), `DagState::new` read every commit value of the
  epoch, because typed-store has no key-only iteration. By estimate that is about 3 GB on
  mainnet (about 4 KB per commit).
  - (a) Recommended. A table from commit index to commit digest, written in the same batch as
    the commit. Restart reads 36 bytes per commit and hashes the tree again, which is about two
    million hashes for one million commits. Memory use does not change.
  - (b) A table of tree nodes. Restart reads O(log n) nodes, and a proof reads O(log n) nodes
    from the store, so memory drops to O(log n). It needs more code and puts store reads on the
    path that serves commit sync.
  - (c) Rebuild the tree in a background task after start. Until it finishes, the validator
    signs witnesses without a commit tree and serves no certified commits.
- **D3** Observers stay out of scope (N3). andll has not decided it explicitly; the branch
  follows it, and D4 is the one observer issue that andll decided.
- **D4 Observers and blocks with an invalid Ed25519 signature.** andll decided: "validators can
  check eddsa signatures when they are provided, just not rely solely on them (but case where
  someone supplies incorrect eddsa signature should not be allowed)". Implemented in commit
  "consensus: verify the Ed25519 signature of a block when it has one" (gap 11). Before it,
  validators skipped the Ed25519 check, so they accepted a block whose witness was valid and
  whose Ed25519 signature was not. Observers verify Ed25519 (N3) and rejected such a block on
  every path, so one Byzantine validator could stall every observer and the fullnodes that sync
  through observers. Now a block needs a valid witness, and its Ed25519 signature must verify
  when present. Remaining: validators accept a block without an Ed25519 signature, and observers
  reject it, so a Byzantine validator can still stall observers by omitting the signature. The
  fix is witnesses for observers (Later PRs), or a required signature while observers depend
  on it.
- **D5 How a reader learns the next epoch's keys.** andll has not decided it. The branch binds
  the keys in the checkpoint tree: the leaf of the last checkpoint of an epoch is the hash of the
  checkpoint digest and of the next epoch's committee, and the certificate of that checkpoint
  carries the committee. No on-chain or on-wire format changes. The alternative is a new
  `CheckpointCommitment` in `EndOfEpochData` (plan unit 8). It changes `CheckpointSummary`, so
  it follows the two-PR rule, and every reader of the summary then sees the keys.
- **D6 Which certificates nodes keep.** andll decided it on 2026-12-10: "remember we wanted to
  only keep one latest signature per epoch (for checkpoints at least) and use merkle proofs in
  certificate instead", and "its probably one cert per epooch, i would limit checkpoint merkle
  tree to per epoch scope". The tree covers one epoch. A node keeps the newest verified witness
  of each validator for the current epoch, in memory, and one certificate per past epoch: the
  certificate of its last checkpoint, about 280 KB on mainnet. Its witnesses sign the whole tree
  of the epoch, so with the checkpoint summaries, which nodes keep, it certifies every checkpoint
  of the epoch. A node keeps the leaves of the current epoch only. A node builds the certificate
  of any checkpoint on request, with a path per signed tree size. A sync job asks for the
  certificate of its last checkpoint, and a peer answers with the highest checkpoint at or below
  it that the peer can certify.
  - Disk on mainnet: a past epoch costs about 0.5 MB, the kept certificate (about 280 KB) and the
    post-quantum committee (about 230 KB, ML-DSA-65 public keys of 1,952 bytes). The leaves of
    the current epoch grow to about 14 MB. Validators also keep block witnesses in the consensus
    store, which is pruned (item 7 and the witness pruning commit).
  - A fullnode that follows the newest checkpoints fetches one certificate per sync job, about
    280 KB on mainnet. andll: "lets start w/o artificial delay for full nodes (but keep todo that
    we can implement it in the future)". The TODO is in `sync_to_checkpoint`.
  - An earlier version of the branch stored a certificate every 32 checkpoints, about 3 GB per
    epoch, and all nodes had to use the same interval.

## Gaps

In implementation order. Each item names the criterion it serves. Items 11 to 15 come from
andll's `/code-review xhigh` run of 2026-12-09: findings on the signature field (11), observer
peers in commit sync and block sync (12), witness-less own blocks after a restart (13), observers
and invalid Ed25519 signatures (14, D4), and genesis with the flag on (15). Items 16 to 20 come
from andll's request for checkpoint certificates that do not depend on BLS (G7, G8). Items 21 to
29 come from andll's `/code-review xhigh` run of 2026-12-10: items 8 and 21 to 24 are fixed in
commit 27, and items 25 to 29 wait.

- [x] **1. Require the witness (G1).** Commit "consensus: authenticate blocks by their
  witnesses instead of Ed25519 signatures". `BlockVerifier::verify_and_vote` takes the received
  witness. When `requires_witness` holds (the constant, the flag, and a validator rather than an
  observer), `SignedBlockVerifier` verifies the Ed25519 signature only when the block has one
  (item 11), and `authenticate_by_witness` rejects the block with `InvalidBlockWitness` when the
  witness is missing or invalid, or when the author has no registered key (`NoRegisteredKey`,
  commit "consensus: reject blocks of authorities without post-quantum keys"). This covers
  `handle_send_block` (and the subscription stream), block sync, and the fetch of the own last
  block. No cache records a rejected block reference, so the same
  block with a valid witness is accepted later. Commit sync still attaches witnesses only when
  present, because the certified commit authenticates its blocks.
- [x] **2. Commit sync accepts no certifier blocks under PQ certification (G2).** Same commit.
  With a commit certificate the server sends no certifier blocks and the fetcher ignores any it
  receives. With the constant, `pq_commit_certification` holds whenever the flag is on, so a
  validator always requires a certificate from a validator peer. The vote path remains for
  observers and for the constant set to false: with the flag on, certifier blocks then count as
  votes on their Ed25519 signatures but do not enter the DAG or the transaction vote tracker.
  The metric `commit_sync_pq_certified_without_vote_quorum` is gone.
- [x] **3. D1 visibility (G1).** Commit "consensus: reject blocks of authorities without
  post-quantum keys". At start, `report_authorities_without_keys` sets the gauge
  `pq_stake_without_keys` and logs an error that lists the authorities without keys.
  `WitnessSigner::new` logs an error when the own key is missing, not registered, or differs
  from the registered key, because every peer rejects the blocks of this validator.
- [x] **4. Snapshot restore (G4).** Commit "snapshot restore: read the post-quantum keys into the
  epoch start state". `setup_db_state` builds the epoch start state with
  `epoch_start_state_with_pq_keys`, as reconfiguration does, through an adapter that reads the
  dynamic fields from the restored objects. No test restores a snapshot with keys yet (gap 10).
  Before, `setup_db_state` built the epoch start state with `into_epoch_start_state()`, which has
  no PQ keys. A restored validator neither signs nor
  verifies witnesses until the next epoch, and under G1 its peers reject its blocks. Read the
  keys with `epoch_start_state_with_pq_keys` over the restore DB.
- [x] **5. Commit tree persistence (G5, D2).** Commit "consensus: rebuild the commit tree from a
  table of commit digests". The consensus store has a `commit_digests` table from commit index
  to commit digest, written in the same batch as each commit, in every epoch. `DagState::new`
  rebuilds the tree from it (`read_commit_tree_leaves`). If the table misses a commit, the
  leaves come from the commits in chunks of 1,000, and a warning is logged. That happens only
  for an epoch whose DB a binary without the table started, and such a binary cannot run an
  epoch with the flag on. Measured in a release build with one million
  commits of 100 blocks each in RocksDB: reading the table takes 0.17 s and building the tree
  0.25 s. Reading the leaves from the commits, as the fallback does, takes 15.2 s.
- [x] **6. Witness retention covers block sync (G4).** Commit "consensus: keep block witnesses
  for as long as block sync requests them". Pruning kept witnesses down to the GC round of 200
  commits back. A validator runs block sync (periodic sync, and the blocks it accepts from
  `send_block` and their missing ancestors) until it is
  `commit_sync_batch_size * COMMIT_LAG_MULTIPLIER` commits behind the quorum commit index (500
  with the default parameters), and it requests blocks above its own GC round. A validator 200
  to 500 commits behind therefore requested blocks whose witnesses its peers had deleted, and
  rejected them. It still caught up, because commit sync schedules every full batch of commits
  below the quorum commit index, but its block sync requests failed and counted honest peers in
  `invalid_blocks`. `witness_retention_commits()` now keeps witnesses for twice that lag: 1,000
  commits with the default parameters, about 350 MB of witnesses on mainnet. The margin covers
  peers whose last commit is ahead of the quorum commit index.
- [ ] **7. Pruning across restarts (G4).** After a restart, `stored_witnesses` holds only the
  references of recovered blocks. Older stored witnesses stay until the epoch's consensus DB is
  dropped, which is up to the retention window per restart. Fill it from a scan of the
  `block_witnesses` table at open.
- [x] **8. Blocks without witnesses in block sync responses (G4).** Commit 27. A block sync
  response that held one block without a witness failed as a whole, and the validator asked
  another peer. An honest peer sends such a block when it has only a copy without a witness, for
  example a block it got by commit sync from a peer that had pruned the witness. The fetcher now
  skips that block and keeps the rest of the response (`is_missing_witness`). The block comes
  from another peer or with its certified commit. An invalid witness still fails the response.
  Test: `synchronizer::tests::verify_blocks_skips_blocks_without_witnesses`.
- [ ] **9. Simtest determinism.** fastcrypto ML-DSA signing is hedged with `OsRng`. Check that
  seeded simtests stay deterministic with witnesses on, and use a seeded signer in simtests if
  they do not.
- [ ] **10. Tests (G6).**
  - [x] Unit `block_verifier::test_witness_replaces_ed25519_signature`: a block with its
    author's or no Ed25519 signature is accepted on its witness; a block with another
    authority's signature, or a signature field of 1, 65 or 1 MiB bytes, is rejected even with a
    valid witness (item 11); a block with a valid Ed25519 signature and a missing, malformed,
    other block's or other signer's witness is rejected; the same block is accepted afterwards
    with a valid witness; a block of an authority without a key is rejected with a valid Ed25519
    signature (`Missing`) and with another authority's witness (`NoRegisteredKey`); observers
    and the flag off use Ed25519 and reject a block without a signature.
  - [x] Unit `peers_pool::test_get_known_peers_as_validator`: when blocks need witnesses,
    observer peers are not sync targets (item 12).
  - [x] `authority_node::test_authority_without_its_key_proposes_after_restart_with_it`: an
    authority whose registered key is not configured proposes nothing while the others commit.
    After a restart with its key, its blocks are committed (item 13). The tests for items 11,
    12 and 13 fail with their fix reverted.
  - [x] `authority_node::test_committee_with_block_witnesses`: authority 3 has no key. Every
    authority commits, and no authority commits a block of authority 3. The gauge
    `pq_stake_without_keys` reads 1.
  - [x] e2e `test_block_witnesses_certify_commits_and_checkpoints`: epoch 0 runs with the flag
    off while validators register keys. Epoch 1 upgrades to a protocol version with the flag on
    and every validator certifies commits and checkpoints by witnesses.
  - [x] Unit `test_witness_pruning` checks that the default retention is twice the block sync
    lag (item 6).
  - [x] Unit `verify_commits_with_pq_certificates`: with a certificate, certifier blocks are not
    parsed or returned; without one, they count as votes on Ed25519 and are not returned.
  - [x] `authority_node::test_consensus_runs_on_witnesses_without_ed25519`: every authority
    proposes blocks without Ed25519 signatures (test-only hook
    `OMIT_ED25519_SIGNATURE_FOR_TESTS`), and no committed block has one. All authorities commit,
    and a restarted authority catches up by PQ-certified commit sync and commits again. With
    `REQUIRE_PQ_BLOCK_SIGNATURE` set to false the test fails.
  - [x] Unit `dag_state::test_commit_tree_recovery`: the commit tree rebuilt from the
    `commit_digests` table, and from the commits when the table is empty, equals the tree built
    during the epoch. `store_tests::read_and_scan_commits` reads the table in both stores
    (item 5).
  - [ ] Simtests from the plan, with the flag on: restart, a validator that lost its consensus DB, a
    validator 50 commits behind (block sync), a validator 600 commits behind (commit sync), epoch
    change, and a validator that signs a wrong root.
  - [ ] Snapshot restore: a test that the restored epoch start state lists the keys (item 4).
  - [x] Unit `checkpoint_pq_certificate_tests` (sui-types): witnesses of a quorum certify a
    checkpoint, and two of four do not; a certificate fails for another checkpoint, for a
    repeated or unknown signer, for a member without a key, for a witness of another signer, of
    another epoch or malformed; the certificate of the last checkpoint fails with another or no
    next epoch committee, and a committee on another checkpoint is rejected.
  - [x] Unit `pq_witnesses` tests (sui-core): `trees_of_a_quorum_certify_the_checkpoints_that_they_cover`
    builds verifying certificates of any certified checkpoint, and of the certified one for a
    later request. `one_certificate_certifies_every_checkpoint_of_a_past_epoch`: after a restart
    the tree comes from the stored leaves; the store keeps the certificate of the last checkpoint,
    which carries the next epoch's committee; the next epoch deletes the leaves, and the store
    builds a verifying certificate with one path of every checkpoint of the past epoch from the
    kept certificate and the summaries. `a_node_that_syncs_builds_certificates_from_verified_ones`:
    a node that keeps a verified certificate and the leaves builds certificates of earlier
    checkpoints (items 16, 18 and 20).
  - [x] Unit `checkpoint_pq_certificate_tests::witnesses_of_equal_tree_sizes_share_a_path`:
    witnesses of two tree sizes verify with one path per size; a missing path or a path that no
    witness uses fails (item 20).
  - [x] Unit `state_sync::tests::a_pinned_checkpoint_releases_held_checkpoints_into_the_tree`:
    the checkpoints that a pinned checkpoint releases get leaves. It fails without the fix (item
    20).
  - [x] Unit `state_sync::tests::a_node_fetches_a_missing_epoch_certificate`: the state sync
    message fetches a certificate of a checkpoint from a peer, verifies it and keeps it (item
    20).
  - [x] Unit `tree_tracker_tests::the_newest_pending_entry_is_verified_after_an_older_one`
    (item 19).
  - [x] Unit `state_sync::tests::sync_job_requires_pq_certificates`: checkpoints with valid BLS
    certificates stay out of the store under a certificate below the quorum. When the peer
    certifies a checkpoint before the last one, the node inserts the checkpoints up to it and
    keeps the certificate, and the rest wait for a later certificate. It fails with
    `REQUIRE_PQ_CHECKPOINT_CERTIFICATES` set to false (item 17).
  - [x] e2e `test_state_sync_requires_pq_checkpoint_certificates`: the fullnode of the cluster
    syncs epoch 1 under certificates and builds verifying certificates of its checkpoints; a
    validator restarts in epoch 1 and certifies checkpoints again; every node keeps the
    certificate of the last checkpoint of epoch 1, which carries the committee of epoch 2, and
    builds verifying certificates of other checkpoints of epoch 1 from it; the fullnode syncs
    epoch 2; a new fullnode syncs from genesis through epochs 1 and 2 (items 16 to 19).
- [x] **11. Ed25519 signature verified when present (G1, N1, D4).** Commit "consensus: verify
  the Ed25519 signature of a block when it has one". With the witness required,
  `SignedBlockVerifier` skipped `verify_signature`. Validators then accepted blocks with an
  invalid Ed25519 signature that observers reject (D4), and the signature field had no size
  bound, so a Byzantine author could fill it with megabytes that every validator stores and
  serves. A block may now omit the signature, and a signature that is present must verify,
  which also bounds the field to 64 bytes.
- [x] **12. Sync only from validators (G1, G2).** Commit "consensus: sync blocks and commits
  only from validators when blocks need witnesses". A validator with observer peers in
  `parameters.observer.peers` used them as sync targets. The observer service sends no
  certificate, so commit sync accepted their commits on Ed25519 votes, which broke G2. It also
  sends no witnesses, so every block sync response from them failed. When `requires_witness`
  holds, `PeersPool::get_known_peers` returns only peers of the validator service.
- [x] **13. No proposals without a witness signer (G4).** Commit "consensus: propose no blocks
  without a witness signer when blocks need witnesses". A validator without a usable key proposed
  blocks that every peer rejects. After a restart with the key, its next block referenced the
  last of those blocks, so peers held its new blocks until that block fell below their GC round.
  The proposer now skips proposals while there is no witness signer
  (`core_skipped_proposals{reason="no_witness_signer"}`).
- [x] **14. Observers and invalid Ed25519 signatures (N3).** Decided as D4 and done by item 11.
  A block without an Ed25519 signature still stalls observers (D4).
- [x] **15. Genesis with post-quantum keys.** Commit "genesis: register the post-quantum keys of
  validators, and turn block witnesses on in version 147 on devnet":
  - `GenesisValidatorInfo` has an optional `pq_key` (public key and proof of possession, Base64
    in YAML). Genesis configs without it still load. `validate` checks the proof.
  - `sui_system::genesis::create_with_pq_pubkeys` takes the keys and proofs in the order of the
    validators, and stores each key as the current Protocol role key of the candidate validator
    before activation. `validate_pq_pubkey` verifies each proof in Move. `create` keeps its
    signature and calls the same code without keys.
  - The builder calls `create_with_pq_pubkeys` when the validators have keys and the genesis
    version has `validator_pq_pubkeys`. Either every validator has a key or none has. The genesis
    digest covers the keys when present, so genesis without keys keeps its digest. The output
    check compares each stored key with the configured one. A genesis version with witnesses and
    no keys logs a warning.
  - `Genesis::epoch_start_state(chain)` reads the keys as reconfiguration does, and
    `AuthorityStore::open` and `TestAuthorityBuilder` use it with the chain that the node
    follows. State sync takes the same chain to decide which epochs need certificates. A test
    cluster with `with_chain_override(Chain::Mainnet)` therefore runs without witnesses, though
    its genesis digest belongs to no known chain.
  - `ValidatorGenesisConfig` has a `pq_key_pair`, generated from the builder's RNG or, when a
    config file has none, from the OS. The node config gets it as `pq-key-pair`.
  - With witnesses on by default, 8 of the 608 e2e simtests failed, and they pass after these
    changes: the four tests with mock system packages turn both flags off, because those
    packages cannot store keys; `enable_validator_pq_pubkeys(false)` also turns witnesses off;
    validators that join through `execute_add_validator_transactions` register a key; the two
    chain-override smoke tests needed the chain change above.
  - TODO: `sui validator make-validator-info` writes no PQ key, so a genesis ceremony cannot
    start a network whose genesis version has witnesses.
- [x] **16. Checkpoint certificates (G7, G8).** Commits "sui-core: store post-quantum
  checkpoint certificates and keep the checkpoint tree across restarts" and "checkpoints: keep
  one post-quantum certificate per epoch". `CheckpointWitnesses` keeps the newest verified
  witness of each validator, and builds the certificate of any certified checkpoint from them,
  with the path of the checkpoint in each signed tree. Once a quorum certifies the last
  checkpoint of the epoch, it stores that certificate in `pq_epoch_certificates`, the one
  certificate that the node keeps for the epoch. For a past epoch,
  `CheckpointStore::get_pq_checkpoint_certificate` builds certificates from it and a tree of the
  checkpoint summaries (D6, item 20). For the last checkpoint of an epoch, the builder reads the next epoch's
  committee from the state after the epoch change transaction, in the way that reconfiguration
  reads it, and stores it in `pq_committees` in the batch of the checkpoint. The checkpoint
  executor commits the outputs of that transaction only after the checkpoint is built, so the
  builder reads the objects that the transaction wrote or removed from its outputs, and other
  objects from the store. Every node also stores the committee of its own epoch start state, at
  start and at each reconfiguration.
- [x] **17. State sync requires certificates (G7).** Commits "state sync: insert checkpoints of
  epochs with post-quantum keys only under post-quantum certificates" and "checkpoints: keep one
  post-quantum certificate per epoch". The new RPC `get_checkpoint_pq_certificate` serves a
  certificate of the highest checkpoint at or below the requested one that the node can
  certify. `sync_to_checkpoint` holds the checkpoints that pass the BLS and chain checks, asks
  for the certificate of the last checkpoint of the job or of the epoch, and inserts the held
  checkpoints up to the certified one. It keeps the certificate, writes the leaves of the
  inserted checkpoints, and stores the committee that the certificate of a last checkpoint
  carries. Every node therefore runs the checkpoint tree of its epoch, and fullnodes serve
  certificates to other fullnodes. A peer that serves an invalid certificate is marked as not on
  the same chain. At the first epoch with keys, the job fails until the node reconfigures into
  the epoch, because only its epoch start state has the keys. A job that inserts nothing while
  it waits for a certificate or a committee waits one second before it ends. The event loop
  starts the next job at once, and that job reads the held checkpoints from the cache of
  `peer_heights` without network requests, so without the wait the jobs repeat with no pause.
- [x] **18. Checkpoint tree across restarts (G8).** Same commits as item 16. The builder writes
  each leaf to `pq_checkpoint_leaves` in the batch of the checkpoint, and state sync writes the
  leaves of the checkpoints that it inserts. `CheckpointWitnesses::start`, which every node calls
  when it creates the epoch store, rebuilds the tree from them and deletes the leaves of earlier
  epochs, whose trees come from the summaries (item 20). Before, the tree came from `locally_computed_checkpoints`, which
  the executor prunes when the last checkpoint of the epoch executes and fork recovery clears,
  and which does not hold the next epoch's committee. Fork recovery now clears the leaves with
  the locally computed checkpoints.
- [x] **19. End of epoch (G8).** A validator stops signing when it reconfigures, so its newest
  witness can be the only one that covers the last checkpoint. Commit "shared-crypto: keep the
  newest pending tree of each signer": `TreeTracker` keeps the largest pending entry of each
  signer next to the smallest one. A validator waits for up to 30 seconds before it shuts down
  consensus, until it stores the certificate of the last checkpoint. Its blocks keep carrying
  witnesses meanwhile.
- [x] **20. Checkpoint leftovers.** Commits "checkpoints: keep past epochs small, one path per
  tree size, leaves of pinned checkpoints, and missing epoch certificates" and "snapshot restore:
  read the post-quantum keys into the epoch start state".
  - Disk: Sui keeps every checkpoint summary (the pruner deletes contents, not summaries), and a
    leaf is the summary digest. The store builds the tree of a past epoch from the summaries,
    with the last leaf binding the committee that the kept certificate carries, and caches the
    tree of the epoch that it built last. `CheckpointWitnesses::start` deletes the leaves of
    earlier epochs. A past epoch costs about 0.5 MB on disk (D6).
  - A certificate has one path per signed tree size (`proofs`), not one per entry. `verify`
    rejects a path that no witness uses. A certificate of a past epoch has one path.
  - The checkpoints that a pinned checkpoint releases get leaves. A released last checkpoint of
    an epoch gets its leaf only when the store knows the next epoch's committee, which the leaf
    binds.
  - A node that ends an epoch without its certificate, after the end-of-epoch timeout or
    because it did not build the last checkpoint, fetches it from peers: sui-node sends the state
    sync message `FetchPqEpochCertificate` at reconfiguration and at startup, and the task
    retries every 5 seconds until a certificate verifies, for up to an hour (item 24).
  - Snapshot restore records the committee of the restored epoch, because its epoch start state
    now holds the keys (item 4). Before, state sync of such a node waited for the committee
    without end.
  - Left open: readers outside state sync get no certificates (N4, a non-goal), and a fullnode
    that follows the newest checkpoints fetches about 280 KB per sync job (D6 TODO).

- [x] **21. State sync across an epoch end with an earlier certificate.** Commit 27. A peer
  answers the request for a certificate of the last checkpoint of an epoch with the certificate
  of the highest checkpoint that it can certify, which an honest peer near the end of the epoch
  has below the last one. The job then held the last checkpoint and went on to the next epoch,
  whose first checkpoint needs the committee that the store gets when it inserts the last
  checkpoint, and `verify_checkpoint` panicked. The job now ends at a last checkpoint that is not
  inserted, and the next job asks again. Test:
  `sync_job_ends_at_the_last_checkpoint_of_an_epoch_without_its_certificate`.
- [x] **22. Checkpoint tree start and state sync.** Commit 27. `CheckpointWitnesses::start` read
  the stored leaves and then registered the tree with the store. State sync writes a leaf and
  then appends it to the tree that the store has, so a leaf written between the read and the
  registration reached neither, and every later leaf failed to append for the rest of the epoch.
  `start` now registers the tree first and holds the tree's lock until the stored leaves are
  appended; `append` ignores leaves that the tree holds. Test:
  `the_tree_keeps_leaves_that_state_sync_writes_while_it_starts`, which failed in 3 of 3 runs
  with the old order.
- [x] **23. Witness table compaction.** Commit 27. The `block_witnesses` column family in RocksDB
  used FIFO compaction like the other consensus tables, so deleted witnesses and their tombstones
  stayed on disk until the epoch's DB was dropped. It now uses level compaction. Tidehunter has
  its own configuration. No test: the change is a column family option.
- [x] **24. Epoch certificate fetch tasks.** Commit 27. State sync keeps at most one task per
  epoch, and a task stops after 720 attempts, one hour. Before, each request started a task that
  retried without end when no quorum certified the last checkpoint. Test: the second request in
  `a_node_fetches_a_missing_epoch_certificate` starts no task.
- [ ] **25. Byzantine trees in a kept certificate.** `get_pq_checkpoint_certificate` derives
  certificates of a past epoch from the kept certificate with one path, for the tree of the
  whole epoch. A certificate that state sync keeps can hold a valid entry whose tree is larger,
  signed by a Byzantine validator, and the derived certificates then miss its path, so
  requesters mark the honest server as being on another chain. Keep only the entries whose tree
  has the size of the epoch, and check that they reach a quorum, before storing.
- [ ] **26. Key registration and witnesses in one version.** Version 147 turns on key
  registration and witnesses together. A devnet that upgrades from 146 starts the first epoch of
  147 with no keys and halts. Private-testnet starts from a genesis with keys, so the run is not
  affected. Before a merge to main, witnesses need a later version than key registration, and
  validators need to register keys in between.
- [ ] **27. Archive sync.** `process_archive_checkpoint` inserts checkpoints on BLS alone and
  writes no leaves. A fullnode that catches up from the archive in an epoch with keys has holes
  in its checkpoint tree. Apply the certificate check on that path, or turn archive summary sync
  off in epochs with keys.
- [ ] **28. Cost of certificates of past epochs.** Any peer can request certificates of past
  epochs. Each request for an epoch other than the cached one rebuilds the epoch's tree from the
  summaries on a tokio worker. Add a rate or inflight limit to the route, build the tree in
  `spawn_blocking`, and cache more than one epoch.
- [ ] **29. Certifier blocks where witnesses are optional.** With the flag on and commits
  certified by votes (observers, or `REQUIRE_PQ_BLOCK_SIGNATURE` false), commit sync drops the
  certifier blocks instead of passing them to core (item 2). Block sync fetches them again. Keep
  the old path when `requires_witness` does not hold.

Done:

- [x] Witness format, keys and flag, witnesses in consensus, commit tree, Sui plumbing,
  checkpoint tree, and the e2e test: commits 1 to 7 of the branch.
- [x] Witness pruning: commit "consensus: delete stored block witnesses below the witness
  floor".
- [x] G2 commit certification: commit "consensus: commit sync certifies commits with
  post-quantum certificates". The validator service ends each response at its PQ certified
  commit index and sends a commit certificate. The fetcher requires witnesses from a quorum of
  stake. It applies whenever the flag is on (D1). Tests: the
  `commit_tree` certificate tests and `verify_commits_with_pq_certificates`.

## Next milestone: private-testnet run

andll on 2026-12-10: "write down the PT run as a next milestone (but dont trigger deploy w/o my
expliciti say so). i'll run review before this". The run deploys the branch to private-testnet
with block witnesses on. Blocks, commit sync and checkpoint sync there rely on post-quantum
verification, and counters show it. Nothing is pushed or deployed until andll has reviewed the
branch and says to deploy.

Before the run:

- [x] **P1. Protocol version.** Version 147 turns `consensus_pq_block_witnesses` on for chains
  other than mainnet and testnet. andll chose a normal version over a switch for private-testnet
  alone, so every local cluster and simtest starts with witnesses. Version 147 is not in a
  release branch (`releases/sui-v1.86.0-release` has 146). Private-testnet starts from its own
  genesis, so its chain is `Chain::Unknown`, unless the deploy sets `protocol_config_override`,
  which becomes `SUI_PROTOCOL_CONFIG_CHAIN_OVERRIDE` in the genesis step. The run leaves it
  empty. Devnet is also `Chain::Unknown`: a devnet genesis by the `sui` binary of this branch
  generates keys (P2), and a genesis ceremony does not (item 15).
- [x] **P2. Keys at activation.** Every validator needs a registered key when the flag turns on,
  or its blocks are rejected (D1), and the network halts when such validators hold more than a
  third of the stake. andll chose genesis with keys on 2026-12-10: "i think we should just do pq
  in genesis if its not too much trouble". The options were:
  - The upgrade path that the e2e test uses. Genesis runs the version before P1. Each validator
    gets an ML-DSA-65 key in `pq-key-pair` of its node config, and its account calls
    `sui_system::update_validator_next_epoch_pq_pubkey` with the key and a proof of possession in
    epoch 0. Epoch 1 upgrades to the P1 version. No CLI command does the call or the proof of
    possession yet, so the run needs a tool for them. The upgrade does not wait for keys: a
    validator should support the P1 version only once its key is registered for the next epoch.
  - Genesis with keys (item 15). The flag is then on from epoch 0, and the genesis tooling of
    private-testnet must generate the keys.

  Item 15 is done. The deploy workflow runs `sui genesis --from-config` with the
  `validator_config_info` entries of `templates/private-testnet.yaml` in sui-operations (126
  validators), with the `sui` binary of the deployed commit. An entry without `pq_key_pair` gets
  a new key, and `sui genesis` writes it to the validator's node config, so the template needs no
  change. The genesis transaction carries about 5.3 KB of key and proof per validator, about
  660 KB for 126 validators. The test `genesis_registers_post_quantum_keys` builds a genesis of
  126 validators.
- [ ] **P3. Counters that show reliance on post-quantum signatures.** Present:
  `pq_block_witnesses_signed`, `pq_block_witnesses_verified` and `pq_block_witnesses_invalid` per
  authority, `pq_stake_without_keys`, `pq_commit_tree_observations`, `pq_certified_commit_index`,
  `commit_sync_pq_certified_commits`, `pq_checkpoint_tree_observations`, `pq_certified_checkpoint`.
  To add:
  - Consensus: the Ed25519 outcome of each accepted block (absent or valid), next to the
    witness verified for the same block.
  - State sync: certificates verified and rejected, and checkpoints inserted under a post-quantum
    certificate, after a pinned checkpoint, or in an epoch without keys. In epochs with keys the
    last two stay at 0.
  - Dashboard panels for the counters, and alerts on `pq_stake_without_keys` above 0 and on
    `pq_block_witnesses_invalid`.
- [ ] **P4. Robustness.** Item 8 is done, because restarts during the run send blocks through
  block sync, and so are items 21 to 24 from the review of 2026-12-10. Run a simtest with more
  validators, restarts and several epochs (item 10). Items 7 and 25 to 29 can wait: item 7 only
  keeps witnesses until the epoch ends, the run has no Byzantine validator or peer (25, 28),
  starts from a genesis with keys (26), and syncs no fullnode from an archive (27). Item 29 was
  not checked on the run's observer, `lax-ptn3-obs-00`.
- [ ] **P5. Build.** Rebase on main. The tidehunter build of sui-core, sui-node and consensus-core
  passes on the branch as of commit 27. When andll says to deploy: push the branch and run
  `pulumi-sui-deploy.yaml` with the full SHA and `build_with_tidehunter=true`.

The run checks:

- From genesis, `pq_block_witnesses_verified` grows for every authority on every validator, and
  `pq_block_witnesses_invalid` stays at 0.
- `pq_certified_commit_index` and `pq_certified_checkpoint` follow the newest commit and
  checkpoint within seconds.
- Fullnodes insert the checkpoints of epochs with keys only under post-quantum certificates.
  Their lag behind BLS certification and the certificate traffic of about 280 KB per sync job
  (D6) are measured.
- At an epoch change every node keeps the epoch's certificate, and no node needs to fetch it.
- A validator restart and a fullnode restart.
- At the target load: CPU time of signing and verifying, bandwidth, and consensus latency against
  a run without witnesses.

andll decided on 2026-12-10: keys come from genesis (P2), and every validator still sends
Ed25519 signatures, which peers verify without relying on them alone (D4): "yes sstill send
eddsa signatures and validate them for correctness (but dont rely just on them)". The run has no
validator without Ed25519 signatures. The unit test `test_witness_replaces_ed25519_signature`
shows that a block without an Ed25519 signature is accepted on its witness.

## Later PRs (outside the goal)

- Rollout (D1): every validator registers a key before the protocol version that turns the flag
  on, and the network must not upgrade while validators without keys hold too much stake. The
  e2e test registers keys in epoch 0 and upgrades in epoch 1, but nothing checks the stake
  without keys before an upgrade. A network that starts with the flag on gets its keys from
  genesis (item 15).
- Commit certificates carry every covering witness, which is about 80 signatures and 280 KB per
  response on mainnet. A smaller certificate could pick a minimal quorum.
- Checkpoint certificates for readers outside state sync (N4), and smaller certificates: a
  signer bitmap instead of authority names. Build on the types of #28868.
- Decide the checkpoint leaf: the digest here, or
  `Blake2b(BCS(IntentMessage(intent, summary)) || epoch)` as in #28868.
- Observers (N3): witnesses on the observer stream and commit certificates for observer commit
  sync. Until then a Byzantine validator can stall observers with blocks that have no Ed25519
  signature (D4).
- The trackers run on the consensus core thread under the `DagState` write lock, and
  `CheckpointWitnesses` runs under a mutex. Production may want a channel and a task.
- Memory: the commit tree holds the whole epoch (about 82 MB on mainnet) and the checkpoint tree
  holds about 23 MB. D2 (b) would remove the first.
- Bandwidth: 3.5 KB per block, about 6.5 MB/s per validator on mainnet. Consider signing fewer
  blocks or another aggregation.
- No CLI registers a key (the first branch had `sui validator update-metadata pq-pub-key`), and
  test clusters do not generate keys (the e2e test writes them into node configs).
- Equivocation: two witnesses of one signer with the same size and different last leaves. An
  honest validator on a fork also produces them, so it is an alarm, not a proof.
- Old binaries ignore the new prost fields by the encoding rules. No test covers it.
- Plan unit 8: drop the Ed25519 block signature (N1) and BLS checkpoint signatures.
- Workspace `cargo xclippy -- -D warnings` stops on lints in the untracked
  `crates/sui-types/tests/zz_audit_C7-B03_zip_truncation.rs`. Use `--keep-going` and ignore it.

## Design

Each block proposal signs one `SignedInfos` with the validator's ML-DSA-65 key:
`[ConsensusBlock: Singular(BlockDigest), Checkpoint: MerkleTree(checkpoints built this epoch),
ConsensusCommit: MerkleTree(commits of this epoch)]`. The signed message and the signature form
the block's witness. The block digest does not cover the witness. The witness travels next to
the block on the network, is stored in its own table, and is attached to `VerifiedBlock` in
memory. A receiver checks the signature and entry 0. Entries 1 and 2 never decide block
acceptance. A tracker per tree compares each signer's root with the local root at the same size,
keeps the newest verified entry and one pending witness per signer, and reports the largest size
that a quorum of stake covers. A local root hashes about lg(n) nodes, so the tracker keeps the
local trees of the last 1,024 sizes that it checked and computes each root once, not once per
signer (commit 28).

### Commits

| # | Commit | Crates |
|---|---|---|
| 1 | Signed-info format: classes at fixed positions (block, checkpoint, commit), `SignedTree.last_leaf`, `MerkleAccumulator` that keeps the raw leaves, `TreeTracker` | shared-crypto |
| 2 | Keys and flag: `consensus_pq_block_witnesses` (off in every version), `PqPublicKey`, `PqSignature`, `PqKeyPair`, `Authority.pq_key` | sui-protocol-config, consensus-config |
| 3 | Block witnesses in consensus: sign in the proposer, verify on receive, carry on subscribe, send and fetch, `block_witnesses` table, `BlockWitnessHandler` hook for sui-core | consensus-core |
| 4 | Commit tree in `DagState`: append in `add_commit`, rebuild from the stored commits, tracker, metrics | consensus-core |
| 5 | Sui plumbing: node config key, epoch start state V2 with keys read through #28858, `ConsensusManager` passes the key and the hook | sui-config, sui-types, sui-node, sui-core |
| 6 | Checkpoint tree in sui-core: append in `CheckpointBuilder::write_checkpoint` before the BLS signature goes to consensus, rebuild from `locally_computed_checkpoints`, tracker, metrics | sui-core |
| 7 | e2e test: validators register keys, change epoch, and certify commits and checkpoints by witnesses | sui-e2e-tests |
| 8 | Witness pruning below the witness floor | consensus-core |
| 9 | Commit sync certified by PQ commit certificates | consensus-core |
| 10 | Blocks authenticated by witnesses instead of Ed25519 signatures (`REQUIRE_PQ_BLOCK_SIGNATURE`); no certifier blocks in PQ commit sync | consensus-core |
| 11 | Commit tree rebuilt from a `commit_digests` table | consensus-core |
| 12 | Blocks of authorities without keys rejected; commit sync always PQ-certified; `pq_stake_without_keys`; e2e test enables the flag by protocol upgrade | consensus-core, sui-e2e-tests |
| 13 | Witness retention derived from the block sync lag threshold | consensus-core |
| 14 | The Ed25519 signature of a block is verified when present; the witness stays required | consensus-core |
| 15 | Sync only from validator peers when blocks need witnesses | consensus-core |
| 16 | No proposals without a witness signer when blocks need witnesses | consensus-core |
| 17 | `TreeTracker` keeps the largest pending entry of each signer | shared-crypto |
| 18 | `PqCheckpointCertificate`, `PqCommittee` and the checkpoint leaf; `PqWitness` encoding shared with consensus; store traits read and write certificates and committees | consensus-config, consensus-core, sui-types |
| 19 | Certificates stored by validators; tree rebuilt from stored leaves; next epoch's committee bound in the last leaf; end-of-epoch wait; committees recorded at start and reconfiguration | sui-core, sui-node |
| 20 | State sync serves certificates and inserts checkpoints of epochs with keys only under them | sui-network |
| 21 | e2e test: state sync requires certificates, across a restart, two epoch changes and a new fullnode | sui-e2e-tests |
| 22 | One kept certificate per epoch (D6): certificates built on request from the newest witnesses and Merkle paths; every node runs the checkpoint tree; state sync asks for one certificate per job | sui-types, sui-core, sui-node, sui-network |
| 23 | e2e test: nodes build certificates of any checkpoint, before and after the epoch ends | sui-e2e-tests |
| 24 | Past epochs' trees from the summaries and leaves deleted per epoch; one path per tree size; leaves for checkpoints that a pinned checkpoint releases; a missing epoch certificate fetched from peers | sui-types, sui-core, sui-network, sui-node |
| 25 | Snapshot restore builds the epoch start state with the post-quantum keys | sui-snapshot |
| 26 | Genesis registers the keys of validators; version 147 turns witnesses on for devnet chains; swarm configs generate keys; the node's chain decides the genesis epoch start state and the epochs that need certificates; e2e test of witnesses from genesis | sui-framework, sui-genesis-builder, sui-config, sui-swarm-config, sui-protocol-config, sui-core, sui-network, sui-node, sui-e2e-tests |
| 27 | Review fixes: a sync job ends at a last checkpoint of an epoch without its certificate; the checkpoint tree registers before it reads the stored leaves; block sync skips blocks without witnesses; level compaction for the witness table; one epoch certificate fetch per epoch for up to an hour | consensus-core, sui-core, sui-network, sui-node |
| 28 | The tree tracker computes the local root of each signed size once and keeps the last 1,024; the accumulator documents its hash cost per append, root and proof | shared-crypto |

### Transport

- Subscription stream and `send_block`: a `witness` bytes field in `SubscribeBlocksResponse`
  (tag 3) and `SendBlockRequest` (tag 2), carried in `ExtendedSerializedBlock.witness`. Empty
  means none. Old binaries ignore the field.
- `fetch_blocks` and `fetch_latest_blocks`: with the flag on, each payload is a
  `SerializedBlockEnvelope` with a `witness` field (tag 3), the flag-gated framing that slim
  propagation uses. Only the validator service frames this way. The observer service stays raw.
- `fetch_commits`: a `commit_certificate` bytes field in `FetchCommitsResponse` (tag 3). A
  response with a certificate holds no certifier blocks.
- With `REQUIRE_PQ_BLOCK_SIGNATURE`, a block without a valid witness is rejected on every path
  except commit sync. In commit sync a witness that does not verify is dropped and counted.
- State sync: a new anemo method `get_checkpoint_pq_certificate`, from a sequence number to an
  optional `PqCheckpointCertificate` of the highest checkpoint at or below it, in its epoch, that
  the peer can certify. A peer with an older binary answers with an error, and the node asks
  another peer.
