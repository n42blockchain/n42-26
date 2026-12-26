# devlog-322: the block rewards in the answer of the RPC (2026-12-26)

## Decision

`eth_getBlockByHash` and `eth_getBlockByNumber` of a Profile-1 chain show the rewards of a block as `withdrawals`
with `index = 2 * height + place`: the coinbase's reward has place 0, the faucet's place 1. `validatorIndex` is 0 and
the amount is in gwei. The factor is 2 also on a chain without a faucet. A block without rewards shows `[]`.

An explorer takes the index of a withdrawal as unique in the whole chain (Blockscout: the primary key of its table).
With the place alone every block has the same indexes, and Blockscout stops storing blocks.

Only the answer changes. The body, the wire, the roots and the withdrawal that the executor credits keep the place as
the index: changing it there would change what the block is.

## Details

- `n42_node::reward_rpc::block_module` answers both methods over reth's `EthBlocks::rpc_block` and numbers the rewards.
  `n42-node` puts it in the place of reth's methods on a chain whose genesis declares Profile 1. The layer that resolves
  `latest` to the committed head works on the request, so it holds for these methods as before.
- Alternative: another index in `gov5_rewards_to_withdrawals`. Not taken, that list is compared with the block's own.

## State

Unit tests: two blocks in a row with both rewards, one reward, none; the parameters.

Seven members, a chain with a reward of 1 coin for the coinbase and for the faucet, Blockscout 12.2.0 at one of them:
246 rewards of 123 blocks have the right index, receiver and amount in the node's answer and in the explorer, and the
explorer has every token, transfer, balance and inner call that was compared. With the place alone as the index the
explorer repeated a failing insert, and had none of these.
