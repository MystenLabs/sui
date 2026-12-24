# Validator Tool

## Overview

This document is focused on using Validator Tool.

**Caveat: this tool only supports Pending Validators and Active Validators at the moment.**

## Preparation

1. Make sure you have completed all the [prerequisites](https://docs.sui.io/devnet/build/install).

2. Build the `sui` binary, which you will need for the genesis ceremony. This step can be done on any machine you like. It does not have to be done on the machine on which you will run the validator.

    1. Clone the git repo:

           git clone git@github.com:MystenLabs/sui.git && cd sui

    2. Check out the commit we will be using for the testnet:

           git checkout testnet

    3. Build sui binary

           cargo build --bin sui

    4. Remember the path to your binary:

           export SUI_BINARY="$(pwd)/target/debug/sui"

3. Run the following command to set up your Sui account and CLI environment. 

    1. If this is the first time running this program, it will ask you to provide a Sui Fullnode Server URL and a meaningful environment alias. It will also generate a random key pair in `sui.keystore` and a config `client.yaml`. Swap in your validator account key if you already have one.

    2. If you already set it up, simply make sure 
      a. `rpc` is correct in `client.yaml`. 
      b. `active_address` is correct in `client.yaml`.
      b. `sui.keystore` contains your account key pair.

    If at this point you can't find where `client.yaml` or `sui.keystore` is or have other questions, read [Sui Client CLI tutorial](https://docs.sui.io/devnet/build/cli-client).

``` bash
$SUI_BINARY client
```

4. To test you are connected to the network and configured your config correctly, run the following command to display your validator info.

``` bash
$SUI_BINARY validator display-metadata
```



## Using Validator Tool

#### Print Help Info
``` bash
$SUI_BINARY validator --help
```

#### Display Validator Metadata
``` bash
$SUI_BINARY validator display-metadata
```

or 

``` bash
$SUI_BINARY validator display-metadata <validator-address>
```
to print another validator's information.

#### Update Validator Metadata
Run the following to see how to update validator metadata. Read description carefully about when the change will take effect.
``` bash
$SUI_BINARY validator update-metadata --help
```

You can update the following on-chain metadata:
1. name
2. description
3. image URL
4. project URL
5. network address
6. p2p address
7. primary address
8. worker address
9. protocol public key
10. network public key
11. worker public key

Notably, only the first 4 metadata listed above take effect immediately.

If you change any metadata from points 5 to 11, they will be changed only after the next epoch - **for these, you'll want to restart the validator program immediately after the next epoch, with the new key files and/or updated `validator.yaml` config. Particularly, make sure the new address is not behind a firewall.**

Run the following to see how to update each metadata.
``` bash
$SUI_BINARY validator update-metadata --help
```

The post-quantum worker key below follows a different order: the validator loads a new key file before the epoch change, unless the file replaces a post-quantum key made from the current worker key that is in effect or registered for the next epoch. The same goes for the post-quantum network key, unless it replaces another one that is in effect or registered for the next epoch.

#### Add a Post-Quantum Worker Key
A validator can sign its consensus blocks with an Ed25519 + FN-DSA-512 worker key. The network accepts such a key only while the protocol features `validator_pq_pubkeys` and `consensus_pq_block_signatures` are on. The validator must run a release that reads Ed25519 + FN-DSA-512 worker key files: an older release does not start with such a file.

If your validator has a worker key staged for the next epoch, wait until that key takes effect before you start. The registration in step 3 refuses a key file while another worker key is staged.

1. Make a key file that holds your current Ed25519 worker key and a new FN-DSA-512 key:

``` bash
$SUI_BINARY validator make-pq-worker-key <worker-key-path> <pq-worker-key-path>
```

   The command prints the Ed25519 public key of the new file and the digest of its FN-DSA-512 key. Check that the Ed25519 key equals `workerPublicKey` in the output of `$SUI_BINARY validator display-metadata <validator-address>`. A node that loads a file made from another key, such as the network key, does not start. Note the digest with the file: the node log names FN-DSA-512 keys by these digests.

2. The file has mode 0600, so only its owner can read it. Install a copy that the user that runs `sui-node` owns, for example with `sudo install -o sui -g sui -m 600 <pq-worker-key-path> /opt/sui/key-pairs/worker-pq.key`. Keep `<pq-worker-key-path>` for step 3 and as a backup. Point `worker-key-pair` in `validator.yaml` at the copy and restart the validator. Until the key takes effect, the validator signs its blocks with the Ed25519 key alone. At consensus start, the node logs `The committee of this epoch has no FN-DSA-512 protocol key for this node`, which shows that it loaded an Ed25519 + FN-DSA-512 key. The line does not name the key, so check that the copy is the file you register in step 3, for example with `sudo cmp <pq-worker-key-path> /opt/sui/key-pairs/worker-pq.key`.

3. Register the key:

``` bash
$SUI_BINARY validator update-metadata pq-worker-pub-key <pq-worker-key-path>
```

4. The key takes effect at the start of the epoch after the one in which the registration transaction executes. With `--serialize-unsigned-transaction`, which goes before `pq-worker-pub-key` (`update-metadata --serialize-unsigned-transaction pq-worker-pub-key <pq-worker-key-path>`), the transaction can execute in a later epoch than the one in which you ran the command. From then on, a node that does not hold the key on record stops at consensus start, and its log names the key on record and the key that the node loaded, if any.

Keep a backup of the key file. A registered key cannot be removed: while it is in effect, the node must load it. To go back to the Ed25519 key alone, rotate the worker key. A worker key rotation leaves a registered post-quantum key unused until you register a key made from the new worker key. A rotation back to the worker key that the post-quantum key was made from makes that key apply again, so from that epoch the node must load its file.

To replace the FN-DSA-512 key, run `make-pq-worker-key` on your copy of the key file that the validator loads. The new file keeps the Ed25519 key and holds a new FN-DSA-512 key. If no post-quantum key made from the current worker key is in effect or registered for the next epoch, follow steps 2 to 4 with the new file. If one is, register the new file now, and restart the validator with a copy of it installed as in step 2 immediately after the epoch in which the new key takes effect starts, as for the keys in the list above. A key registered for the next epoch counts because it takes effect first if the new registration executes in a later epoch than that key's registration, or does not execute: a node that holds the new file then stops. At the epoch change in which the new key takes effect, the node stops until it restarts with the new file. Load the new file only once your node has entered that epoch, which it shows by stopping at consensus start with a log line that names both keys by their digests. A node that loads the new file while it is still in an earlier epoch, for example while it catches up, stops in that epoch until it loads the old file, as with an Ed25519 worker key rotation.

#### Add a Post-Quantum Network Key
A validator can have an ML-DSA-44 key for TLS next to its Ed25519 network key, which stays in use. The network accepts such a key only while the protocol feature `validator_pq_pubkeys` is on, and the command below registers one for an active validator only. Registering a key does not put it into use: validators use these keys only once a later protocol version turns that on. The validator must run the same release as the `sui` binary that makes the key file, or a later one. Releases before v1.87 ignore `pq-network-key`.

1. Make a key file:

``` bash
$SUI_BINARY validator make-pq-network-key <pq-network-key-path>
```

   The command prints the digest of the public key. Note it with the file: step 3 prints the digest of the key that it registers.

2. If another post-quantum network key is in effect or registered for the next epoch, do step 3 first, and this step right after the epoch change in which the new key takes effect. The file has mode 0600, so only its owner can read it. Install a copy that the user that runs `sui-node` owns, for example with `sudo install -o sui -g sui -m 600 <pq-network-key-path> /opt/sui/key-pairs/network-pq.key`. Keep `<pq-network-key-path>` for step 3 and as a backup. A node that cannot read the file, or finds another kind of key in it, does not start. Add the copy to `validator.yaml` and restart the validator:

``` yaml
pq-network-key:
  ml-dsa-44:
    path: /opt/sui/key-pairs/network-pq.key
```

   For a first key, this changes nothing yet: other nodes keep authenticating the validator by its Ed25519 network key. The node does not log which key it loaded, so check that the copy is the file you register in step 3, for example with `sudo cmp <pq-network-key-path> /opt/sui/key-pairs/network-pq.key`.

3. Register the key:

``` bash
$SUI_BINARY validator update-metadata pq-network-pub-key <pq-network-key-path>
```

   Check in the transaction effects that `status` is `Success`, and note `executed_epoch`.

4. The key takes effect at the start of the epoch after `executed_epoch`. With `--serialize-unsigned-transaction`, which goes before `pq-network-pub-key` (`update-metadata --serialize-unsigned-transaction pq-network-pub-key <pq-network-key-path>`), the transaction can execute in a later epoch than the one in which you ran the command. Once a protocol version turns these keys on for consensus, consensus peers accept only the key in effect from the validator, so a node that does not hold it drops out of consensus.

To replace the key, follow these steps with a new file. Keep a backup of the key file: a registered key can be replaced but not removed, and rotating the Ed25519 network key does not retire it. If the file leaks, replace the key. If you registered the wrong file, register another one before the epoch ends. Registering the key in effect again does not undo that: the command refuses it. A validator that leaves the committee loses its registered key. It has to register it again once it is back, so it has no key on record in its first epoch back.

#### Operation Cap
Operation Cap allows a validator to authorizer another account to perform certain actions on behalf of this validator. Read about [Operation Cap here](sui_for_node_operators.md#operation-cap).

The Operation Cap holder (either the validator itself or the delegatee) updates its Gas Price and reports validator peers with the Operation Cap.

#### Update Gas Price
To update Gas Price, run

```bash
$SUI_BINARY validator update-gas-price <gas-price>
```

if the account itself is a validator and holds the Operation Cap. Or 

```bash
$SUI_BINARY validator update-gas-price --operation-cap-id <operation-cap-id> <gas-price>
```

if the account is a delegatee.

#### Report Validators
To report validators peers, run

```bash
$SUI_BINARY validator report-validator <reportee-address>
```

Add `--undo-report false` if it intents to undo an existing report.

Similarly, if the account is a delegatee, add `--operation-cap-id <operation-cap-id>` option to the command.

if the account itself is a validator and holds the Operation Cap. Or 

```bash
$SUI_BINARY validator update-gas-price --operation-cap-id <operation-cap-id> <gas-price>
```

if the account is a delegatee.


#### Become a Validator / Join Committee
To become a validator candidate, first run

```bash
$SUI_BINARY validator make-validator-info <name> <description> <image-url> <project-url> <host-name> <gas_price>
```

This will generate a `validator.info` file and key pair files. The output of this command includes:
  1. Four key pair files (Read [more here](sui_for_node_operators.md#key-management)). ==Set their permissions with the minimal visibility (chmod 600, for example) and store them securely==. They are needed when running the validator node as covered below.
    a. If you follow this guide thoroughly, this key pair is actually copied from your `sui.keystore` file.
  2. `validator.info` file that contains your validator info. **Double check all information is correct**.

Then run 

``` bash
$SUI_BINARY validator become-candidate {path-to}validator.info
```

to submit an on-chain transaction to become a validator candidate. The parameter is the file path to the validator.info generated in the previous step. **Make sure the transaction succeeded (printed in the output).**

At this point you are validator candidate and can start to accept self staking and delegated staking. 

**If you haven't, start a fullnode now to catch up with the network. When you officially join the committee but is not fully up-to-date, you cannot make meaningful contribution to the network and may be subject to peer reporting hence face the risk of reduced staking rewards for you and your delegators.**

Once you collect enough staking amount, run

``` bash
$SUI_BINARY validator join-committee
```

to become a pending validator. A pending validator will become active and join the committee starting from next epoch.


#### Leave Committee

To leave committee, run

``` bash
$SUI_BINARY validator leave-committee
```

Then you will be removed from committee starting from next epoch.

#### Offline Signing
For security reasons, you may want to sign transactions on a separate machine (e.g., an air-gapped machine). You can use the `--serialize-unsigned-transaction` flag with the following commands to get the base64 encoded transaction data without executing it:
- `become-candidate`
- `join-committee`
- `leave-committee`
- `update-metadata`
- `update-gas-price`
- `report-validator`

Example:
```bash
$SUI_BINARY validator update-gas-price 1000 --serialize-unsigned-transaction
```
Output:
```
Serialized transaction for signing: <BASE64_STRING>
```
You can then sign this payload using `sui keytool sign` and execute it using `sui client execute-signed-tx`.

**Note:** If you are using a multisig account, ensure that your active address in the Sui CLI is set to your multisig address before running these commands. You can set it using:
```bash
$SUI_BINARY client switch --address <MULTISIG_ADDRESS>
```

### Generate the payload to create PoP

Serialize the payload that is used to generate Proof of Possession. This allows the signer to take the payload offline for an Authority protocol BLS keypair to sign.

``` bash
$SUI_BINARY validator serialize-payload-pop --account-address $ACCOUNT_ADDRESS --protocol-public-key $BLS_PUBKEY
Serialized payload: $PAYLOAD_TO_SIGN
```
