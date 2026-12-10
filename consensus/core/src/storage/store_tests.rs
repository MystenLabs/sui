// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use consensus_config::AuthorityIndex;
use consensus_types::block::{BlockDigest, BlockRef};
use rstest::rstest;
use tempfile::TempDir;

use super::{Store, WriteBatch, mem_store::MemStore, rocksdb_store::RocksDBStore};
use crate::{
    block::{TestBlock, VerifiedBlock},
    commit::{CommitDigest, TrustedCommit},
};

/// Test fixture for store tests. Wraps around various store implementations.
#[allow(clippy::large_enum_variant)]
enum TestStore {
    RocksDB((RocksDBStore, TempDir)),
    Mem(MemStore),
}

impl TestStore {
    fn store(&self) -> &dyn Store {
        match self {
            TestStore::RocksDB((store, _)) => store,
            TestStore::Mem(store) => store,
        }
    }
}

fn new_rocksdb_teststore() -> TestStore {
    let temp_dir = TempDir::new().unwrap();
    TestStore::RocksDB((
        RocksDBStore::new(temp_dir.path().to_str().unwrap()),
        temp_dir,
    ))
}

fn new_mem_teststore() -> TestStore {
    TestStore::Mem(MemStore::new())
}

#[rstest]
#[tokio::test]
async fn test_store_read(
    #[values(new_rocksdb_teststore(), new_mem_teststore())] test_store: TestStore,
) {
    let store = test_store.store();

    let written_blocks: Vec<VerifiedBlock> = vec![
        VerifiedBlock::new_for_test(TestBlock::new(1, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(1, 0).build()),
        VerifiedBlock::new_for_test(TestBlock::new(1, 2).build()),
        VerifiedBlock::new_for_test(TestBlock::new(2, 3).build()),
    ];
    store
        .write(WriteBatch::default().blocks(written_blocks.clone()))
        .unwrap();

    {
        let refs = vec![written_blocks[0].reference()];
        let read_blocks = store
            .read_blocks(&refs)
            .expect("Read blocks should not fail");
        assert_eq!(read_blocks.len(), 1);
        assert_eq!(read_blocks[0].as_ref().unwrap(), &written_blocks[0]);
    }

    {
        let refs = vec![
            written_blocks[2].reference(),
            written_blocks[1].reference(),
            written_blocks[1].reference(),
        ];
        let read_blocks = store
            .read_blocks(&refs)
            .expect("Read blocks should not fail");
        assert_eq!(read_blocks.len(), 3);
        assert_eq!(read_blocks[0].as_ref().unwrap(), &written_blocks[2]);
        assert_eq!(read_blocks[1].as_ref().unwrap(), &written_blocks[1]);
        assert_eq!(read_blocks[2].as_ref().unwrap(), &written_blocks[1]);
    }

    {
        let refs = vec![
            written_blocks[3].reference(),
            BlockRef::new(1, AuthorityIndex::new_for_test(3), BlockDigest::default()),
            written_blocks[2].reference(),
        ];
        let read_blocks = store
            .read_blocks(&refs)
            .expect("Read blocks should not fail");
        assert_eq!(read_blocks.len(), 3);
        assert_eq!(read_blocks[0].as_ref().unwrap(), &written_blocks[3]);
        assert!(read_blocks[1].is_none());
        assert_eq!(read_blocks[2].as_ref().unwrap(), &written_blocks[2]);

        let contain_blocks = store
            .contains_blocks(&refs)
            .expect("Contain blocks should not fail");
        assert_eq!(contain_blocks.len(), 3);
        assert!(contain_blocks[0]);
        assert!(!contain_blocks[1]);
        assert!(contain_blocks[2]);
    }
}

#[rstest]
#[tokio::test]
async fn scan_blocks(
    #[values(new_rocksdb_teststore(), new_mem_teststore())] test_store: TestStore,
) {
    let store = test_store.store();

    let written_blocks = vec![
        VerifiedBlock::new_for_test(TestBlock::new(9, 0).build()),
        VerifiedBlock::new_for_test(TestBlock::new(10, 0).build()),
        VerifiedBlock::new_for_test(TestBlock::new(10, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(11, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(11, 3).build()),
        VerifiedBlock::new_for_test(TestBlock::new(12, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(13, 2).build()),
        VerifiedBlock::new_for_test(TestBlock::new(13, 1).build()),
    ];
    store
        .write(WriteBatch::default().blocks(written_blocks.clone()))
        .unwrap();

    {
        let scanned_blocks = store
            .scan_blocks_by_author(AuthorityIndex::new_for_test(1), 20)
            .expect("Scan blocks should not fail");
        assert!(scanned_blocks.is_empty(), "{:?}", scanned_blocks);
    }

    {
        let scanned_blocks = store
            .scan_blocks_by_author(AuthorityIndex::new_for_test(1), 12)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 2, "{:?}", scanned_blocks);
        assert_eq!(
            scanned_blocks,
            vec![written_blocks[5].clone(), written_blocks[7].clone()]
        );
    }

    let additional_blocks = vec![
        VerifiedBlock::new_for_test(TestBlock::new(14, 2).build()),
        VerifiedBlock::new_for_test(TestBlock::new(15, 0).build()),
        VerifiedBlock::new_for_test(TestBlock::new(15, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(16, 3).build()),
    ];
    store
        .write(WriteBatch::default().blocks(additional_blocks.clone()))
        .unwrap();

    {
        let scanned_blocks = store
            .scan_blocks_by_author(AuthorityIndex::new_for_test(1), 10)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 5, "{:?}", scanned_blocks);
        assert_eq!(
            scanned_blocks,
            vec![
                written_blocks[2].clone(),
                written_blocks[3].clone(),
                written_blocks[5].clone(),
                written_blocks[7].clone(),
                additional_blocks[2].clone(),
            ]
        );
    }

    {
        let scanned_blocks = store
            .scan_last_blocks_by_author(AuthorityIndex::new_for_test(1), 2, None)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 2, "{:?}", scanned_blocks);
        assert_eq!(
            scanned_blocks,
            vec![written_blocks[7].clone(), additional_blocks[2].clone()]
        );

        let scanned_blocks = store
            .scan_last_blocks_by_author(AuthorityIndex::new_for_test(1), 0, None)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 0);
    }
}

#[rstest]
#[tokio::test]
async fn scan_blocks_in_range(
    #[values(new_rocksdb_teststore(), new_mem_teststore())] test_store: TestStore,
) {
    let store = test_store.store();

    let written_blocks = vec![
        VerifiedBlock::new_for_test(TestBlock::new(9, 0).build()),
        VerifiedBlock::new_for_test(TestBlock::new(10, 0).build()),
        VerifiedBlock::new_for_test(TestBlock::new(10, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(11, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(11, 3).build()),
        VerifiedBlock::new_for_test(TestBlock::new(12, 1).build()),
        VerifiedBlock::new_for_test(TestBlock::new(13, 2).build()),
        VerifiedBlock::new_for_test(TestBlock::new(13, 1).build()),
    ];
    store
        .write(WriteBatch::default().blocks(written_blocks.clone()))
        .unwrap();

    // Author 1 blocks: round 10, 11, 12, 13

    // No blocks in range [20, 30)
    {
        let scanned_blocks = store
            .scan_blocks_by_author_in_range(AuthorityIndex::new_for_test(1), 20, 30, 10)
            .expect("Scan blocks should not fail");
        assert!(scanned_blocks.is_empty());
    }

    // Range [10, 12) with no limit — should return rounds 10, 11
    {
        let scanned_blocks = store
            .scan_blocks_by_author_in_range(AuthorityIndex::new_for_test(1), 10, 12, 100)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 2);
        assert_eq!(
            scanned_blocks,
            vec![written_blocks[2].clone(), written_blocks[3].clone()]
        );
    }

    // Range [10, 14) with limit 1 — should return only round 10
    {
        let scanned_blocks = store
            .scan_blocks_by_author_in_range(AuthorityIndex::new_for_test(1), 10, 14, 1)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 1);
        assert_eq!(scanned_blocks, vec![written_blocks[2].clone()]);
    }

    // Range [10, 14) with limit 3 — should return rounds 10, 11, 12
    {
        let scanned_blocks = store
            .scan_blocks_by_author_in_range(AuthorityIndex::new_for_test(1), 10, 14, 3)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 3);
        assert_eq!(
            scanned_blocks,
            vec![
                written_blocks[2].clone(),
                written_blocks[3].clone(),
                written_blocks[5].clone(),
            ]
        );
    }

    // Range [10, 14) unlimited — should return all 4 blocks for author 1
    {
        let scanned_blocks = store
            .scan_blocks_by_author_in_range(AuthorityIndex::new_for_test(1), 10, 14, 100)
            .expect("Scan blocks should not fail");
        assert_eq!(scanned_blocks.len(), 4);
        assert_eq!(
            scanned_blocks,
            vec![
                written_blocks[2].clone(),
                written_blocks[3].clone(),
                written_blocks[5].clone(),
                written_blocks[7].clone(),
            ]
        );
    }

    // start_round >= end_round — should return empty
    {
        let scanned_blocks = store
            .scan_blocks_by_author_in_range(AuthorityIndex::new_for_test(1), 14, 14, 10)
            .expect("Scan blocks should not fail");
        assert!(scanned_blocks.is_empty());
    }
}

#[rstest]
#[tokio::test]
async fn read_and_scan_commits(
    #[values(new_rocksdb_teststore(), new_mem_teststore())] test_store: TestStore,
) {
    let store = test_store.store();

    {
        let last_commit = store
            .read_last_commit()
            .expect("Read last commit should not fail");
        assert!(last_commit.is_none(), "{:?}", last_commit);
    }

    let written_commits = vec![
        TrustedCommit::new_for_test(
            1,
            CommitDigest::MIN,
            1,
            BlockRef::new(1, AuthorityIndex::new_for_test(0), BlockDigest::default()),
            vec![],
        ),
        TrustedCommit::new_for_test(
            2,
            CommitDigest::MIN,
            2,
            BlockRef::new(2, AuthorityIndex::new_for_test(0), BlockDigest::default()),
            vec![],
        ),
        TrustedCommit::new_for_test(
            3,
            CommitDigest::MIN,
            3,
            BlockRef::new(3, AuthorityIndex::new_for_test(0), BlockDigest::default()),
            vec![],
        ),
        TrustedCommit::new_for_test(
            4,
            CommitDigest::MIN,
            4,
            BlockRef::new(4, AuthorityIndex::new_for_test(0), BlockDigest::default()),
            vec![],
        ),
    ];
    store
        .write(WriteBatch::default().commits(written_commits.clone()))
        .unwrap();

    {
        let last_commit = store
            .read_last_commit()
            .expect("Read last commit should not fail");
        assert_eq!(
            last_commit.as_ref(),
            written_commits.last(),
            "{:?}",
            last_commit
        );
    }

    {
        let scanned_commits = store
            .scan_commits((20..=24).into())
            .expect("Scan commits should not fail");
        assert!(scanned_commits.is_empty(), "{:?}", scanned_commits);
    }

    {
        let scanned_commits = store
            .scan_commits((3..=4).into())
            .expect("Scan commits should not fail");
        assert_eq!(scanned_commits.len(), 2, "{:?}", scanned_commits);
        assert_eq!(
            scanned_commits,
            vec![written_commits[2].clone(), written_commits[3].clone()]
        );
        let scanned_refs = store
            .scan_commit_refs((3..=4).into())
            .expect("Scan commit refs should not fail");
        assert_eq!(
            scanned_refs,
            vec![
                written_commits[2].reference(),
                written_commits[3].reference()
            ]
        );
    }

    {
        let scanned_commits = store
            .scan_commits((0..=2).into())
            .expect("Scan commits should not fail");
        assert_eq!(scanned_commits.len(), 2, "{:?}", scanned_commits);
        assert_eq!(
            scanned_commits,
            vec![written_commits[0].clone(), written_commits[1].clone()]
        );
    }

    {
        let scanned_commits = store
            .scan_commits((0..=4).into())
            .expect("Scan commits should not fail");
        assert_eq!(scanned_commits.len(), 4, "{:?}", scanned_commits);
        assert_eq!(scanned_commits, written_commits,);
    }
}

#[rstest]
#[tokio::test]
async fn test_store_block_witnesses(
    #[values(new_rocksdb_teststore(), new_mem_teststore())] test_store: TestStore,
) {
    use std::sync::Arc;

    use consensus_config::{PqKeyPair, PqScheme};
    use rand::{SeedableRng, rngs::StdRng};
    use shared_crypto::signed_info::{SignedClass, SignedInfos};

    use crate::block_witness::{BlockWitness, block_hash};

    let store = test_store.store();
    let keypair = PqKeyPair::generate(PqScheme::MlDsa65, &mut StdRng::from_seed([3; 32]));
    let witnessed = VerifiedBlock::new_for_test(TestBlock::new(1, 0).build());
    let infos = SignedInfos::new(0).with(SignedClass::ConsensusBlock, block_hash(&witnessed));
    let witness = BlockWitness::sign(infos, &keypair);
    let witnessed = witnessed.with_witness(Arc::new(witness.clone()));
    let bare = VerifiedBlock::new_for_test(TestBlock::new(1, 1).build());
    store
        .write(WriteBatch::default().blocks(vec![witnessed.clone(), bare.clone()]))
        .unwrap();

    let read = store
        .read_blocks(&[witnessed.reference(), bare.reference()])
        .unwrap();
    let read_witness = read[0].as_ref().unwrap().witness().unwrap();
    assert_eq!(read_witness.serialized(), witness.serialized());
    assert_eq!(read_witness.infos(), witness.infos());
    assert!(read[1].as_ref().unwrap().witness().is_none());

    // Scans read the witnesses too.
    let scanned = store
        .scan_blocks_by_author(AuthorityIndex::new_for_test(0), 1)
        .unwrap();
    assert_eq!(
        scanned[0].witness().unwrap().serialized(),
        witness.serialized()
    );
}
