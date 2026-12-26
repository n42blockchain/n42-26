//! Profile 1: the block rewards in the answer of `eth_getBlockByHash` and
//! `eth_getBlockByNumber`.
//!
//! A reward is carried as a withdrawal whose index is its place in the block
//! (`n42_consensus::gov5_rewards`). An explorer takes the index of a withdrawal as unique
//! in the whole chain, so the answer shows `2 * height + place`. The factor is 2 on every
//! chain: a block has at most two rewards, the coinbase's and the faucet's. Bodies, roots
//! and what the executor credits keep the place.

use alloy_eips::BlockId;
use alloy_eips::{BlockNumberOrTag, eip4895::Withdrawal};
use alloy_primitives::B256;
use alloy_rpc_types_eth::Block;
use jsonrpsee::{
    RpcModule,
    types::{ErrorObjectOwned, Params},
};
use reth_rpc_eth_api::{
    FullEthApiTypes, RpcBlock,
    helpers::{EthBlocks, FullEthApi},
};
use serde::de::DeserializeOwned;

/// Rewards of one block at most.
const PLACES: u64 = 2;

fn number_rewards(height: u64, rewards: &mut [Withdrawal]) {
    for (place, reward) in (0..).zip(rewards) {
        reward.index = height.saturating_mul(PLACES).saturating_add(place);
    }
}

fn shown<T, H: alloy_consensus::BlockHeader>(mut block: Block<T, H>) -> Block<T, H> {
    if let Some(rewards) = &mut block.withdrawals {
        number_rewards(block.header.number(), rewards);
    }
    block
}

fn block_params<T: DeserializeOwned>(params: &Params<'_>) -> Result<(T, bool), ErrorObjectOwned> {
    let mut sequence = params.sequence();
    Ok((sequence.next()?, sequence.next()?))
}

async fn answer<Api>(
    api: &Api,
    id: BlockId,
    full: bool,
) -> Result<Option<RpcBlock<Api::NetworkTypes>>, ErrorObjectOwned>
where
    Api: FullEthApi + FullEthApiTypes,
{
    let block = EthBlocks::rpc_block(api, id, full)
        .await
        .map_err(Into::<ErrorObjectOwned>::into)?;
    Ok(block.map(shown))
}

/// Both methods over `api`, in the place of reth's.
pub fn block_module<Api>(api: Api) -> RpcModule<()>
where
    Api: FullEthApi + FullEthApiTypes + Clone + Send + Sync + 'static,
{
    let mut module = RpcModule::new(());
    let by_hash = api.clone();
    module
        .register_async_method("eth_getBlockByHash", move |params, _, _| {
            let api = by_hash.clone();
            async move {
                let (hash, full) = block_params::<B256>(&params)?;
                answer(&api, hash.into(), full).await
            }
        })
        .expect("a fresh module has no eth_getBlockByHash");
    module
        .register_async_method("eth_getBlockByNumber", move |params, _, _| {
            let api = api.clone();
            async move {
                let (number, full) = block_params::<BlockNumberOrTag>(&params)?;
                answer(&api, number.into(), full).await
            }
        })
        .expect("a fresh module has no eth_getBlockByNumber");
    module
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Address, U256};
    use n42_consensus::{Gov5Reward, gov5_rewards_to_withdrawals};
    use serde_json::json;

    fn answered(height: u64, rewards: &[Gov5Reward]) -> serde_json::Value {
        let block: Block<B256> = Block {
            header: alloy_rpc_types_eth::Header::new(alloy_consensus::Header {
                number: height,
                ..Default::default()
            }),
            withdrawals: Some(gov5_rewards_to_withdrawals(rewards).unwrap().into()),
            ..Default::default()
        };
        serde_json::to_value(shown(block)).unwrap()["withdrawals"].take()
    }

    #[test]
    fn the_rewards_of_two_blocks_have_four_indexes() {
        let reward = |byte, gwei: u64| Gov5Reward {
            address: Address::repeat_byte(byte),
            amount: U256::from(gwei) * U256::from(1_000_000_000u64),
        };
        let both = [reward(1, 1_000_000_000), reward(2, 7)];
        let shown = |index: &str, byte: u8, amount: &str| {
            json!({"index": index, "validatorIndex": "0x0",
                "address": Address::repeat_byte(byte), "amount": amount})
        };
        assert_eq!(
            answered(8, &both),
            json!([shown("0x10", 1, "0x3b9aca00"), shown("0x11", 2, "0x7")])
        );
        assert_eq!(
            answered(9, &both),
            json!([shown("0x12", 1, "0x3b9aca00"), shown("0x13", 2, "0x7")])
        );
        // No faucet: the factor stays. No reward: an empty list.
        assert_eq!(
            answered(9, &both[..1]),
            json!([shown("0x12", 1, "0x3b9aca00")])
        );
        assert_eq!(answered(9, &[]), json!([]));
    }

    #[test]
    fn the_parameters_are_a_block_and_a_flag() {
        let read = |raw: &str| block_params::<BlockNumberOrTag>(&Params::new(Some(raw)));
        assert_eq!(read(r#"["0x10",true]"#).unwrap(), (16.into(), true));
        assert_eq!(
            read(r#"["latest",false]"#).unwrap(),
            (BlockNumberOrTag::Latest, false)
        );
        read(r#"["0x10"]"#).unwrap_err();
        read("[]").unwrap_err();
    }
}
