//! gov5 block rewards.
//!
//! gov5's HotStuff `Finalize` credits `hotstuff.devBlockReward` to the coinbase
//! and to `devFaucetAddress`, lists both as the block's rewards and commits to
//! them in the withdrawals-root slot as `hash.DeriveSha(block.Rewards)`: the
//! keccak of the concatenated `RLP([address, amount])` items (the empty list
//! hashes to `keccak256("")`). The credit is part of the state root, so an
//! execution layer that does not apply it disagrees with every block.
//!
//! Inside reth a reward is carried as an EIP-4895 withdrawal: the executor
//! credits withdrawals after the transactions, exactly where gov5 credits its
//! rewards. A reward in wei becomes a withdrawal in gwei, which is exact for
//! every reward gov5 can configure (`devBlockReward` is a whole number of
//! gwei on every deployed chainspec) and rejected otherwise.

use alloy_eips::eip4895::Withdrawal;
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_rlp::{Encodable, Header as RlpHeader};

/// One gov5 block reward: `block.Reward{Address, Amount}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gov5Reward {
    pub address: Address,
    pub amount: U256,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Gov5RewardError {
    #[error("gov5 reward to {address} of {amount} wei is not a whole number of gwei")]
    NotGweiAligned { address: Address, amount: U256 },
    #[error("gov5 reward to {address} of {amount} wei exceeds the withdrawal amount range")]
    TooLarge { address: Address, amount: U256 },
}

const GWEI: u64 = 1_000_000_000;

/// The withdrawals-root gov5 writes for a block's rewards.
pub fn gov5_native_rewards_root(rewards: &[Gov5Reward]) -> B256 {
    let mut encoded = Vec::with_capacity(rewards.len() * 56);
    for reward in rewards {
        let payload_length = reward.address.length() + reward.amount.length();
        RlpHeader {
            list: true,
            payload_length,
        }
        .encode(&mut encoded);
        reward.address.encode(&mut encoded);
        reward.amount.encode(&mut encoded);
    }
    keccak256(encoded)
}

/// Rewards as the withdrawals reth's executor credits after the transactions.
/// The index is the reward's position; gov5 has no validator index.
pub fn gov5_rewards_to_withdrawals(
    rewards: &[Gov5Reward],
) -> Result<Vec<Withdrawal>, Gov5RewardError> {
    rewards
        .iter()
        .enumerate()
        .map(|(index, reward)| {
            let gwei = U256::from(GWEI);
            if reward.amount % gwei != U256::ZERO {
                return Err(Gov5RewardError::NotGweiAligned {
                    address: reward.address,
                    amount: reward.amount,
                });
            }
            let amount =
                u64::try_from(reward.amount / gwei).map_err(|_| Gov5RewardError::TooLarge {
                    address: reward.address,
                    amount: reward.amount,
                })?;
            Ok(Withdrawal {
                index: index as u64,
                validator_index: 0,
                address: reward.address,
                amount,
            })
        })
        .collect()
}

/// gov5's `Finalize` rewards for a block of `beneficiary` (A8, B6):
/// `hotstuff.devBlockReward` to the coinbase and then to `devFaucetAddress`,
/// none when the reward is zero and no faucet entry when the faucet is the
/// zero address. Read from the genesis, so one rule serves the producer and
/// block import.
pub fn gov5_dev_rewards(
    genesis: &alloy_genesis::Genesis,
    beneficiary: Address,
) -> Result<Vec<Gov5Reward>, String> {
    let config = genesis
        .config
        .extra_fields
        .get("hotstuff")
        .and_then(serde_json::Value::as_object)
        .ok_or("native producer requires config.hotstuff")?;
    let amount = config
        .get("devBlockReward")
        .ok_or("native producer requires devBlockReward")?;
    let amount: U256 = amount
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| amount.to_string())
        .parse()
        .map_err(|_| "invalid devBlockReward")?;
    let faucet: Address = config
        .get("devFaucetAddress")
        .and_then(serde_json::Value::as_str)
        .ok_or("native producer requires devFaucetAddress")?
        .parse()
        .map_err(|_| "invalid devFaucetAddress")?;
    let mut rewards = Vec::new();
    if !amount.is_zero() {
        rewards.push(Gov5Reward {
            address: beneficiary,
            amount,
        });
        if !faucet.is_zero() {
            rewards.push(Gov5Reward {
                address: faucet,
                amount,
            });
        }
    }
    Ok(rewards)
}

/// [`gov5_dev_rewards`] as the withdrawals a block of `beneficiary` must
/// carry, exactly: position as index, validator index zero.
pub fn gov5_dev_reward_withdrawals(
    genesis: &alloy_genesis::Genesis,
    beneficiary: Address,
) -> Result<Vec<Withdrawal>, String> {
    gov5_rewards_to_withdrawals(&gov5_dev_rewards(genesis, beneficiary)?)
        .map_err(|error| error.to_string())
}

/// Profile 1 (B6): `carried`, a block's body withdrawals, must be exactly
/// [`gov5_dev_reward_withdrawals`] for its coinbase. gov5 requires
/// `hash(executed rewards) == hash(body rewards)` over the flat
/// `[address, amount]` commitment; the list equality here implies it, and
/// also pins the two EIP-4895 fields gov5 rewards do not have (index =
/// position, validator index 0), which that hash does not cover.
pub fn check_profile1_reward_withdrawals(
    genesis: &alloy_genesis::Genesis,
    beneficiary: Address,
    carried: Option<&[Withdrawal]>,
) -> Result<(), String> {
    let expected = gov5_dev_reward_withdrawals(genesis, beneficiary)
        .map_err(|error| format!("no rewards rule: {error}"))?;
    let Some(carried) = carried else {
        return Err(format!(
            "no withdrawals carried, {} expected",
            expected.len()
        ));
    };
    if carried == expected.as_slice() {
        return Ok(());
    }
    // The peer's list is not echoed back: its length and the first entry
    // that differs say what is wrong.
    let at = carried
        .iter()
        .zip(&expected)
        .position(|(got, want)| got != want)
        .unwrap_or(carried.len().min(expected.len()));
    let entry = |list: &[Withdrawal]| {
        list.get(at)
            .map_or_else(|| "none".to_owned(), |withdrawal| format!("{withdrawal:?}"))
    };
    Err(format!(
        "{} withdrawals carried, {} expected; first difference at entry {at}: expected {}, got {}",
        carried.len(),
        expected.len(),
        entry(&expected),
        entry(carried)
    ))
}

/// The inverse of [`gov5_rewards_to_withdrawals`].
pub fn gov5_withdrawals_to_rewards(withdrawals: &[Withdrawal]) -> Vec<Gov5Reward> {
    withdrawals
        .iter()
        .map(|withdrawal| Gov5Reward {
            address: withdrawal.address,
            amount: U256::from(withdrawal.amount) * U256::from(GWEI),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    const ONE_ETH: u128 = 1_000_000_000_000_000_000;

    /// Chain 94 block 13,540,000: coinbase and faucet each receive 1 ETH.
    fn chain94_rewards() -> Vec<Gov5Reward> {
        vec![
            Gov5Reward {
                address: address!("301631ce4b15f1a0d62a35d6c421dd5a845e555e"),
                amount: U256::from(ONE_ETH),
            },
            Gov5Reward {
                address: address!("42e9819036f61bf665d5f727e8c03121f12f586e"),
                amount: U256::from(ONE_ETH),
            },
        ]
    }

    #[test]
    fn matches_the_live_chain94_withdrawals_root() {
        assert_eq!(
            gov5_native_rewards_root(&chain94_rewards()),
            "0x29c0690c4c8ecb051f4e54d1f2c59b491aa71147e7011bf1531d686dcc5cb53b"
                .parse::<B256>()
                .unwrap()
        );
    }

    #[test]
    fn empty_reward_list_is_keccak_of_nothing() {
        assert_eq!(gov5_native_rewards_root(&[]), keccak256([]));
    }

    #[test]
    fn rewards_round_trip_through_withdrawals() {
        let rewards = chain94_rewards();
        let withdrawals = gov5_rewards_to_withdrawals(&rewards).unwrap();
        assert_eq!(withdrawals.len(), 2);
        assert_eq!(withdrawals[0].index, 0);
        assert_eq!(withdrawals[1].index, 1);
        assert_eq!(withdrawals[0].amount, 1_000_000_000);
        assert_eq!(withdrawals[1].address, rewards[1].address);
        assert_eq!(gov5_withdrawals_to_rewards(&withdrawals), rewards);
    }

    #[test]
    fn sub_gwei_rewards_are_rejected() {
        let reward = Gov5Reward {
            address: Address::ZERO,
            amount: U256::from(1),
        };
        assert!(matches!(
            gov5_rewards_to_withdrawals(std::slice::from_ref(&reward)),
            Err(Gov5RewardError::NotGweiAligned { .. })
        ));
    }

    /// The B6 refusal names the counts and the first differing entry,
    /// never the peer's whole list.
    #[test]
    fn reward_refusal_names_the_first_difference() {
        let mut genesis = alloy_genesis::Genesis::default();
        let coinbase = address!("301631ce4b15f1a0d62a35d6c421dd5a845e555e");
        let faucet = address!("42e9819036f61bf665d5f727e8c03121f12f586e");
        genesis.config.extra_fields.insert(
            "hotstuff".into(),
            serde_json::json!({
                "devBlockReward": ONE_ETH.to_string(),
                "devFaucetAddress": faucet,
            }),
        );
        let due = gov5_dev_reward_withdrawals(&genesis, coinbase).unwrap();
        assert_eq!(
            check_profile1_reward_withdrawals(&genesis, coinbase, Some(&due)),
            Ok(())
        );

        let mut wrong = due.clone();
        wrong[1].amount += 1;
        wrong.extend(std::iter::repeat_n(wrong[0], 50));
        let error =
            check_profile1_reward_withdrawals(&genesis, coinbase, Some(&wrong)).unwrap_err();
        assert!(
            error.starts_with("52 withdrawals carried, 2 expected; first difference at entry 1: "),
            "{error}"
        );
        assert!(
            error.contains(&format!("expected {:?}, got {:?}", due[1], wrong[1])),
            "{error}"
        );
        assert_eq!(error.matches("Withdrawal").count(), 2, "{error}");

        let error =
            check_profile1_reward_withdrawals(&genesis, coinbase, Some(&due[..1])).unwrap_err();
        assert!(
            error.ends_with(&format!("at entry 1: expected {:?}, got none", due[1])),
            "{error}"
        );
        assert_eq!(
            check_profile1_reward_withdrawals(&genesis, coinbase, None).unwrap_err(),
            "no withdrawals carried, 2 expected"
        );
    }
}
