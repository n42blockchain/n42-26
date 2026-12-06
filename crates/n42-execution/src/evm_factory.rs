//! N42 custom EVM factory with randomness precompile at address `0x0302`
//! (N42-native chains only; a Profile-1 chain has none, see
//! [`N42EvmFactory::without_randomness_precompile`]).

use alloy_primitives::address;
use evm2::{
    BaseEvmTypes, ExecutionConfig, Precompiles, SpecId, TxResult, Version,
    precompiles::{Precompile, PrecompileId, PrecompileMap},
    registry::TxRegistry,
};
use reth_evm_ethereum::{EvmFactory, RethEvmFactory};
use std::borrow::Cow;

use crate::precompile_random;

/// Address of the N42 randomness precompile: `0x0302`.
pub(crate) const RANDOMNESS_PRECOMPILE_ADDR: alloy_primitives::Address =
    address!("0000000000000000000000000000000000000302");

/// Build precompiles for a given spec: evm2's Ethereum set, plus the N42
/// randomness precompile when `with_randomness` is set.
/// Cached per (SpecId, with_randomness) — leaked once, reused for all
/// subsequent calls with the same key.
fn n42_precompiles(spec: SpecId, with_randomness: bool) -> &'static PrecompileMap {
    use std::sync::Mutex;

    // Bounded cache: SpecId has ~20 variants, so at most ~40 leaked entries.
    static CACHE: Mutex<Vec<((SpecId, bool), &'static PrecompileMap)>> = Mutex::new(Vec::new());

    let key = (spec, with_randomness);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, precompiles)) = cache.iter().find(|(k, _)| *k == key) {
        return precompiles;
    }

    let mut precompiles = Precompiles::<BaseEvmTypes>::base(spec).as_map().clone();
    if with_randomness {
        precompiles.extend([Precompile::new(
            RANDOMNESS_PRECOMPILE_ADDR,
            PrecompileId::custom("n42-randomness"),
            precompile_random::evm2_precompile_fn,
        )]);
    }
    let leaked: &'static PrecompileMap = Box::leak(Box::new(precompiles));
    cache.push((key, leaked));
    leaked
}

/// N42 EVM factory — produces EVMs with Ethereum precompiles + randomness at
/// `0x0302` (the latter left out for a Profile-1 chain:
/// [`Self::without_randomness_precompile`]).
///
/// Everything else is reth's own evm2 factory, but for the SSTORE instruction,
/// which also reports the slots a transaction wrote (see `dirty_storage`).
#[derive(Debug, Clone, Default)]
pub struct N42EvmFactory {
    inner: RethEvmFactory,
    fast_transfers: bool,
    /// Profile 1: no N42 randomness precompile, the precompile set is exactly
    /// evm2's `Precompiles::base(spec)` (see
    /// [`Self::without_randomness_precompile`]).
    no_randomness: bool,
    /// Test only: leave the registry unguarded so evm2's own refusal can be
    /// exercised (see [`Self::without_upfront_cost_guard`]).
    no_upfront_guard: bool,
}

impl N42EvmFactory {
    /// The factory a node is configured with: the transfer fast path is on
    /// with `N42_FAST_TRANSFER=1`.
    pub fn from_env() -> Self {
        Self::with_fast_transfers(crate::fast_transfer::enabled())
    }

    /// Select the same factory for execution comparisons without mutating process environment.
    pub fn with_fast_transfers(enabled: bool) -> Self {
        Self {
            inner: RethEvmFactory::default(),
            fast_transfers: enabled,
            no_randomness: false,
            no_upfront_guard: false,
        }
    }

    /// The same factory without the N42 randomness precompile: its EVMs have
    /// exactly evm2's `Precompiles::base(spec)`, so `0x0302` is an ordinary
    /// account (not in the precompile set, not pre-warmed, no special gas).
    ///
    /// Profile 1 (the gov5-interop mode) has nothing at `0x0302`: gov5 and
    /// n42-rs execute it as an ordinary account, so a CALL, STATICCALL,
    /// DELEGATECALL or value transfer to it would otherwise diverge in gas,
    /// return data, receipts and state. [`crate::N42EvmConfig`] applies this
    /// for every Profile-1 chain spec; N42-native chains keep the precompile.
    pub fn without_randomness_precompile(mut self) -> Self {
        self.no_randomness = true;
        self
    }

    /// Whether the EVMs carry the N42 randomness precompile at `0x0302`.
    pub const fn randomness_precompile(&self) -> bool {
        !self.no_randomness
    }

    /// Test only: the same factory without n42-26's up-front cost guard, so a
    /// test can reach evm2's own overflow refusal. Never used by a node.
    #[doc(hidden)]
    pub fn without_upfront_cost_guard(mut self) -> Self {
        self.no_upfront_guard = true;
        self
    }

    /// Whether the transfer fast path was asked for.
    pub const fn fast_transfers(&self) -> bool {
        self.fast_transfers
    }

    /// The transaction registry N42 EVMs execute with.
    ///
    /// Ethereum's handlers, with the transfer fast path over types 0, 1 and
    /// 2 when [`Self::fast_transfers`] is set (see `fast_transfer`), every
    /// one behind the up-front cost overflow check (see `upfront_cost`).
    pub fn n42_tx_registry(
        &self,
        spec: SpecId,
    ) -> TxRegistry<BaseEvmTypes, TxResult<BaseEvmTypes>> {
        let base = self.inner.tx_registry(spec);
        let base = if self.fast_transfers {
            crate::fast_transfer::registry(spec, base)
        } else {
            base
        };
        if self.no_upfront_guard {
            return base;
        }
        crate::upfront_cost::guard_registry(base)
    }
}

impl EvmFactory for N42EvmFactory {
    type Types = BaseEvmTypes;
    type SpecId = SpecId;

    fn spec_id(&self, spec: SpecId) -> SpecId {
        self.inner.spec_id(spec)
    }

    fn version(&self, spec: SpecId, chain_id: u64) -> Version {
        self.inner.version(spec, chain_id)
    }

    fn execution_config(&self, spec: SpecId, version: Version) -> ExecutionConfig<BaseEvmTypes> {
        crate::dirty_storage::execution_config(spec, version)
    }

    fn tx_registry(&self, spec: SpecId) -> TxRegistry<BaseEvmTypes, TxResult<BaseEvmTypes>> {
        self.n42_tx_registry(spec)
    }

    fn precompiles(&self, spec: SpecId) -> Precompiles<BaseEvmTypes> {
        Precompiles::new(Cow::Borrowed(n42_precompiles(spec, !self.no_randomness)))
    }

    fn configure_evm(&self, evm: &mut evm2::Evm<'_, BaseEvmTypes>) {
        EvmFactory::configure_evm(&self.inner, evm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use evm2::evm::precompile::PrecompileProvider;

    #[test]
    fn every_spec_has_its_base_precompiles_and_the_randomness_precompile() {
        let factory = N42EvmFactory::default();
        for spec in [
            SpecId::FRONTIER,
            SpecId::BERLIN,
            SpecId::CANCUN,
            SpecId::OSAKA,
        ] {
            let base = Precompiles::<BaseEvmTypes>::base(spec);
            let n42 = factory.precompiles(spec);
            let mut want = PrecompileProvider::<BaseEvmTypes>::addresses(&base);
            want.push(RANDOMNESS_PRECOMPILE_ADDR);
            want.sort_unstable();
            let mut got = PrecompileProvider::<BaseEvmTypes>::addresses(&n42);
            got.sort_unstable();
            assert_eq!(got, want, "{spec:?}");
            assert_eq!(
                RANDOMNESS_PRECOMPILE_ADDR.as_slice(),
                precompile_random::RANDOMNESS_ADDRESS.as_slice()
            );
        }
    }

    #[test]
    fn without_the_randomness_precompile_every_spec_has_exactly_its_base_precompiles() {
        let factory = N42EvmFactory::default().without_randomness_precompile();
        assert!(!factory.randomness_precompile());
        for spec in [
            SpecId::FRONTIER,
            SpecId::BERLIN,
            SpecId::CANCUN,
            SpecId::PRAGUE,
            SpecId::OSAKA,
            SpecId::AMSTERDAM,
        ] {
            let base = Precompiles::<BaseEvmTypes>::base(spec);
            let p1 = factory.precompiles(spec);
            let table = |map: &PrecompileMap| {
                let mut entries: Vec<_> = map
                    .addresses()
                    .map(|address| (address, map.get(&address).map(|p| p.id().clone())))
                    .collect();
                entries.sort_by_key(|(address, _)| *address);
                entries
            };
            let (want, got) = (table(base.as_map()), table(p1.as_map()));
            assert_eq!(got, want, "{spec:?}");
            assert!(!PrecompileProvider::<BaseEvmTypes>::contains(
                &p1,
                &RANDOMNESS_PRECOMPILE_ADDR
            ));
            // Not pre-warmed either: EIP-2929 cold, like any other address.
            let mut warm = evm2::evm::PrewarmSet::new();
            PrecompileProvider::<BaseEvmTypes>::warm_addresses(&p1, &mut warm);
            assert!(warm.is_cold(&RANDOMNESS_PRECOMPILE_ADDR), "{spec:?}");
            for address in base.as_map().addresses() {
                assert!(warm.is_warm(&address), "{spec:?} {address}");
            }
            // The native set of the same spec still has it: the cache keys
            // on both.
            let native = N42EvmFactory::default().precompiles(spec);
            assert!(PrecompileProvider::<BaseEvmTypes>::contains(
                &native,
                &RANDOMNESS_PRECOMPILE_ADDR
            ));
            let mut warm = evm2::evm::PrewarmSet::new();
            PrecompileProvider::<BaseEvmTypes>::warm_addresses(&native, &mut warm);
            assert!(warm.is_warm(&RANDOMNESS_PRECOMPILE_ADDR), "{spec:?}");
        }
    }
}
