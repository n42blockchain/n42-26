//! CP1 history boundary through the provider the RPC uses.
//!
//! A datadir laid out like a CP1 start: blocks 0..=P with the state at P in
//! the state tables and empty changesets (no history below P), then blocks
//! P+1..=H persisted the way the engine persists them. State is read at a
//! block number through `BlockchainProvider::history_by_block_number`, which
//! resolves to reth's `OverlayStateProvider` historical fallback, as
//! `eth_getStorageAt` / `eth_getCode` / `eth_call` at a number do.

use alloy_primitives::{Address, B256, U256, keccak256, map::U256Map};
use evm2::evm::AccountInfo;
use n42_node::cp1_history::mark_history_from_snapshot;
use reth_chain_state::ExecutedBlock;
use reth_errors::ProviderError;
use reth_ethereum_primitives::{Block, EthPrimitives};
use reth_primitives_traits::{Account, RecoveredBlock};
use reth_provider::{
    BlockWriter, DBProvider, DatabaseProviderFactory, ProviderFactory, SaveBlocksInput,
    StateProviderFactory, StaticFileProviderFactory, StaticFileSegment, StaticFileWriter,
    providers::BlockchainProvider,
    test_utils::{MockNodeTypesWithDB, create_test_provider_factory},
};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_storage_api::{
    AccountReader, StageCheckpointWriter, StateProvider, StateWriter, StorageSettings,
    StorageSettingsCache,
};
use reth_trie::{
    HashedPostState, HashedStorage, SortedTrieData, bundle_state::BundleState, updates::TrieUpdates,
};
use std::sync::Arc;

/// The pivot: the state at P is the snapshot's.
const P: u64 = 2;
/// The block that changes Y and creates Z.
const B: u64 = 4;
/// The head.
const H: u64 = 5;

const X: Address = Address::repeat_byte(0x11);
const Y: Address = Address::repeat_byte(0x22);
const Z: Address = Address::repeat_byte(0x33);
const SLOT: B256 = B256::with_last_byte(7);

fn account(balance: u64) -> Account {
    Account {
        balance: U256::from(balance),
        ..Default::default()
    }
}

fn info(balance: u64) -> AccountInfo {
    AccountInfo::default().with_balance(U256::from(balance))
}

fn block(number: u64, parent_hash: B256) -> RecoveredBlock<Block> {
    RecoveredBlock::new_unhashed(
        Block {
            header: alloy_consensus::Header {
                number,
                parent_hash,
                ..Default::default()
            },
            ..Default::default()
        },
        vec![],
    )
}

fn executed(
    block: RecoveredBlock<Block>,
    state: BundleState,
    hashed: HashedPostState,
) -> ExecutedBlock<EthPrimitives> {
    let mut output = (*ExecutedBlock::<EthPrimitives>::default().execution_output).clone();
    output.state = state;
    ExecutedBlock::new(
        Arc::new(block),
        Arc::new(output),
        SortedTrieData::new(
            Arc::new(hashed.into_sorted()),
            Arc::new(TrieUpdates::default().into_sorted()),
        ),
    )
}

/// Blocks 0..=P as the CP1 init leaves them, then P+1..=H persisted with
/// their changesets. B changes Y (balance 5 → 6, SLOT 1 → 2) and creates Z.
fn cp1_datadir() -> ProviderFactory<MockNodeTypesWithDB> {
    let factory = create_test_provider_factory();
    factory.set_storage_settings_cache(StorageSettings::v2());

    let mut parent = B256::ZERO;
    let writer = factory.provider_rw().unwrap();
    for number in 0..=P {
        let block = block(number, parent);
        parent = block.hash();
        writer.insert_block(&block).unwrap();
    }
    // The snapshot state at P: X (balance 10, SLOT 7) is never changed
    // after P, Y is changed at B.
    writer
        .write_hashed_state(
            &HashedPostState::default()
                .with_accounts([
                    (keccak256(X), Some(account(10))),
                    (keccak256(Y), Some(account(5))),
                ])
                .with_storages([
                    (
                        keccak256(X),
                        HashedStorage::from_iter([(keccak256(SLOT), U256::from(7))]),
                    ),
                    (
                        keccak256(Y),
                        HashedStorage::from_iter([(keccak256(SLOT), U256::from(1))]),
                    ),
                ])
                .into_sorted(),
        )
        .unwrap();
    writer
        .save_stage_checkpoint(StageId::Finish, StageCheckpoint::new(P))
        .unwrap();
    writer.commit().unwrap();
    // The init's empty changesets up to and including P.
    let static_files = factory.static_file_provider();
    for number in 0..=P {
        static_files
            .get_writer(number, StaticFileSegment::Receipts)
            .unwrap()
            .increment_block(number)
            .unwrap();
        static_files
            .get_writer(number, StaticFileSegment::AccountChangeSets)
            .unwrap()
            .append_account_changeset(vec![], number)
            .unwrap();
        static_files
            .get_writer(number, StaticFileSegment::StorageChangeSets)
            .unwrap()
            .append_storage_changeset(vec![], number)
            .unwrap();
    }
    static_files.commit().unwrap();

    let mut blocks = Vec::new();
    for number in P + 1..=H {
        let block = block(number, parent);
        parent = block.hash();
        let (state, hashed) = if number == B {
            let state = BundleState::builder(number..=number)
                .state_original_account_info(Y, info(5))
                .state_present_account_info(Y, info(6))
                .state_storage(
                    Y,
                    U256Map::from_iter([(
                        U256::from_be_bytes(SLOT.0),
                        (U256::from(1), U256::from(2)),
                    )]),
                )
                .revert_account_info(number, Y, Some(Some(info(5))))
                .revert_storage(
                    number,
                    Y,
                    vec![(U256::from_be_bytes(SLOT.0), U256::from(1))],
                )
                .state_present_account_info(Z, info(9))
                .revert_account_info(number, Z, Some(None))
                .build();
            let hashed = HashedPostState::default()
                .with_accounts([
                    (keccak256(Y), Some(account(6))),
                    (keccak256(Z), Some(account(9))),
                ])
                .with_storages([(
                    keccak256(Y),
                    HashedStorage::from_iter([(keccak256(SLOT), U256::from(2))]),
                )]);
            (state, hashed)
        } else {
            (
                BundleState::builder(number..=number).build(),
                HashedPostState::default(),
            )
        };
        blocks.push(executed(block, state, hashed));
    }
    let writer = factory.provider_rw().unwrap();
    writer
        .save_blocks(&SaveBlocksInput::new(blocks, P, P, H, H))
        .unwrap();
    writer.commit().unwrap();
    factory
}

fn balance(
    provider: &BlockchainProvider<MockNodeTypesWithDB>,
    at: u64,
    address: Address,
) -> Option<U256> {
    provider
        .history_by_block_number(at)
        .unwrap()
        .basic_account(&address)
        .unwrap()
        .map(|account| account.balance)
}

fn slot(
    provider: &BlockchainProvider<MockNodeTypesWithDB>,
    at: u64,
    address: Address,
) -> Option<U256> {
    provider
        .history_by_block_number(at)
        .unwrap()
        .storage(address, SLOT)
        .unwrap()
}

#[test]
fn state_at_a_number_reads_the_snapshot_value_not_an_empty_one() {
    let factory = cp1_datadir();
    let provider = BlockchainProvider::new(factory.clone()).unwrap();

    // Without the boundary: the mxrp failure. X, which no block above P
    // changed, reads as never written below the head.
    assert_eq!(balance(&provider, P, X), None);
    assert_eq!(slot(&provider, P, X), None);
    assert_eq!(balance(&provider, B - 1, X), None);
    // Y, first changed at B, is already read from B's changeset.
    assert_eq!(balance(&provider, B - 1, Y), Some(U256::from(5)));

    let writer = factory.database_provider_rw().unwrap();
    assert!(mark_history_from_snapshot(&writer, P).unwrap());
    writer.commit().unwrap();
    let provider = BlockchainProvider::new(factory).unwrap();

    for at in P..=H {
        // Unchanged since P: the snapshot value at every height.
        assert_eq!(balance(&provider, at, X), Some(U256::from(10)), "X at {at}");
        assert_eq!(
            slot(&provider, at, X),
            Some(U256::from(7)),
            "X slot at {at}"
        );
        // Y: the P value up to B - 1, the new value from B.
        let (y, y_slot) = if at < B { (5, 1) } else { (6, 2) };
        assert_eq!(balance(&provider, at, Y), Some(U256::from(y)), "Y at {at}");
        assert_eq!(
            slot(&provider, at, Y),
            Some(U256::from(y_slot)),
            "Y slot at {at}"
        );
        // Z, created at B, does not exist before it.
        let z = (at >= B).then(|| U256::from(9));
        assert_eq!(balance(&provider, at, Z), z, "Z at {at}");
    }

    // Below P there is no history: an error, never an empty value. The
    // overlay refuses to revert below the boundary; reth's RPC answers it
    // as "pruned history unavailable" (4444), as it does StateAtBlockPruned.
    let below = provider.history_by_block_number(P - 1).unwrap();
    for result in [
        below.basic_account(&X).map(|_| ()),
        below.storage(X, SLOT).map(|_| ()),
    ] {
        let refused = match &result {
            Err(ProviderError::StateAtBlockPruned(_)) => true,
            Err(ProviderError::InsufficientChangesets {
                requested,
                available,
            }) => *requested < P && *available.start() == P,
            _ => false,
        };
        assert!(refused, "{result:?}");
    }
}
