#!/usr/bin/env python3
# Copyright (c) Mysten Labs, Inc.
# SPDX-License-Identifier: Apache-2.0
"""Make the cluster's genesis and one config per host, natively.

It follows sui-operations' docker/sui-antithesis/genesis/generate.py: it runs
`sui genesis --from-config`, merges the validator overlay into each
validator's config, and writes the fullnode config and the config of an
observer fullnode that follows validator1's consensus. It writes

    <out>/genesis.blob
    <out>/<host>/node.yaml     for validator1-4, fullnode1, observer-fullnode1

Usage: genesis.py SUI OUT [CONFIG_SUI HOST...]

SUI makes the genesis and the validators' configs, except that CONFIG_SUI
makes the configs of the validators named by HOST.
"""

import base64
import os
import shutil
import subprocess
import sys
import tempfile

import yaml
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

HERE = os.path.dirname(os.path.abspath(__file__))


def load(name):
    with open(os.path.join(HERE, name)) as f:
        return yaml.safe_load(f)


def dump(path, config):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(yaml.safe_dump(config, sort_keys=False))


def merge(base, over):
    """Maps merge key by key; anything else in `over` replaces."""
    for key, value in over.items():
        if isinstance(value, dict) and isinstance(base.get(key), dict):
            merge(base[key], value)
        else:
            base[key] = value
    return base


def network_public_key(config):
    """The hex ed25519 public key of a node config's network key pair."""
    seed = base64.b64decode(config["network-key-pair"]["value"])[1:]
    key = Ed25519PrivateKey.from_private_bytes(seed)
    return key.public_key().public_bytes(Encoding.Raw, PublicFormat.Raw).hex()


def generate(sui, template, out):
    """Write genesis.blob and <validator>-8080.yaml to `out`."""
    os.makedirs(out)
    path = out + ".yaml"
    dump(path, template)
    subprocess.run(
        [sui, "genesis", "--from-config", path, "--working-dir", out, "-f"], check=True
    )


def main(sui, out, config_sui=None, *config_hosts):
    os.makedirs(out)
    template = load("genesis.yaml")
    overlay = load("validator.yaml")
    with tempfile.TemporaryDirectory() as work:
        generated = os.path.join(work, "genesis")
        generate(sui, template, generated)
        shutil.move(os.path.join(generated, "genesis.blob"), out)
        other = os.path.join(work, "other")
        if config_hosts:
            generate(config_sui, template, other)

        for validator in template["validator_config_info"]:
            name = validator["name"]
            source = other if name in config_hosts else generated
            with open(os.path.join(source, f"{name}-8080.yaml")) as f:
                config = merge(yaml.safe_load(f), overlay)
            dump(os.path.join(out, name, "node.yaml"), config)

    fullnode = load("fullnode.yaml")
    dump(os.path.join(out, "fullnode1", "node.yaml"), fullnode)

    with open(os.path.join(out, "validator1", "node.yaml")) as f:
        peer = network_public_key(yaml.safe_load(f))
    observer = merge(load("fullnode.yaml"), {
        "fullnode-sync-mode": "consensus-observer",
        "consensus-config": {
            "db-path": "db/consensus_db",
            "db-retention-epochs": 1,
            "parameters": {"observer": {
                "server_port": 8085,
                "peers": [{"public_key": peer, "address": "/dns/validator1/udp/8085"}],
            }},
        },
    })
    dump(os.path.join(out, "observer-fullnode1", "node.yaml"), observer)


if __name__ == "__main__":
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    main(*sys.argv[1:])
