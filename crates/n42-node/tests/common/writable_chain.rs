//! A provider factory whose in-memory blocks the test writes itself, as the
//! engine tree does in a node.

use n42_node::N42Node;
use n42_tx_types::N42Primitives;
use reth_chain_state::{CanonicalInMemoryStateWriter, InMemoryState, InMemoryStateWriter};
use reth_chainspec::ChainSpec;
use reth_db::{DatabaseEnv, test_utils::TempDatabase};
use reth_node_api::NodeTypesWithDBAdapter;
use reth_provider::{
    ProviderFactory,
    providers::{BlockchainProvider, RocksDBBuilder, StaticFileProvider},
};
use reth_storage_overlay::OverlayManager;
use std::{cell::RefCell, sync::Arc};

type Types = NodeTypesWithDBAdapter<N42Node, Arc<TempDatabase<DatabaseEnv>>>;

/// An empty database in a temporary directory, and the writer of the blocks in memory.
pub fn factory_and_writer(
    chain: Arc<ChainSpec>,
) -> (ProviderFactory<Types>, InMemoryStateWriter<N42Primitives>) {
    let datadir = reth_db::test_utils::tempdir_path();
    let static_files = datadir.join("static_files");
    std::fs::create_dir_all(&static_files).expect("static files directory");
    let (state, writer) = InMemoryState::new();
    // As the node's launcher does: the overlays are computed on a pool of their own. Without it
    // they run on the pool of the transaction workers, where a worker can wait for itself.
    let runtime = reth_tasks::Runtime::test();
    let factory = ProviderFactory::new(
        reth_db::test_utils::create_test_rw_db_with_datadir(&datadir),
        chain,
        StaticFileProvider::read_write(static_files).expect("static files"),
        RocksDBBuilder::new(datadir.join("rocksdb"))
            .with_default_tables()
            .build()
            .expect("rocksdb"),
        OverlayManager::with_worker_pool(state, runtime.state_trie_overlay_worker_pool()),
        runtime,
    )
    .expect("provider factory");
    (factory, writer)
}

/// The provider over `factory`, which holds its genesis, and the writer of its canonical state.
pub fn provider_and_writer(
    factory: &ProviderFactory<Types>,
    writer: InMemoryStateWriter<N42Primitives>,
) -> eyre::Result<(
    BlockchainProvider<Types>,
    RefCell<CanonicalInMemoryStateWriter<N42Primitives>>,
)> {
    let writer = CanonicalInMemoryStateWriter::new(factory.chain_info_headers()?, writer);
    let state = writer.canonical_in_memory_state().clone();
    let provider = BlockchainProvider::with_canonical_in_memory_state(factory.clone(), state);
    Ok((provider, RefCell::new(writer)))
}
