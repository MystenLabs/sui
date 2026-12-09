# Copyright (c) Mysten Labs, Inc.
# SPDX-License-Identifier: Apache-2.0
INSTANCE_ID=${1:-sui}
command=(
  cbt
  -instance
  "$INSTANCE_ID"
)
if [[ -n $BIGTABLE_EMULATOR_HOST ]]; then
  command+=(-project emulator)
fi

for table in transaction_bitmap_index transaction_bitmap_index_v2 event_bitmap_index \
    event_bitmap_index_v2 checkpoints checkpoints_by_digest transactions objects objects_v2 \
    object_versions_by_checkpoint epochs watermark_alt protocol_configs protocol_configs_v2 \
    packages packages_by_id packages_by_checkpoint system_packages tx_seq_digest; do
  (
    set -x
    "${command[@]}" createtable $table
    "${command[@]}" createfamily $table sui
    "${command[@]}" setgcpolicy $table sui maxversions=1
  )
done
