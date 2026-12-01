//! Property: every block the Profile-1 builder's includability filter
//! assembles passes the follower's pre-vote check (`deferred_tx_plan` +
//! `check_sender_states`), and every transaction the filter refuses would
//! make the block fail that check. Randomized pools over a few senders, with
//! random nonces (gaps and repeats), gas limits (some summing past the block
//! limit, some below intrinsic gas), values, fee caps against the base fee,
//! tip above cap, creations, calldata, credits between senders and a sender
//! with code.

use alloy_primitives::{Address, B256, Bytes, U256};
use n42_consensus_service::deferred_check::{
    IncludabilityFilter, IntrinsicRules, PlanHeader, PlanTx, SenderState, check_sender_states,
    deferred_tx_plan,
};

/// splitmix64: a small deterministic generator, so a failing seed replays.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

const SENDERS: usize = 6;
const BASE_FEE: u64 = 1_000_000_000;

fn sender(i: usize) -> Address {
    Address::with_last_byte(0x10 + i as u8)
}

/// Parent post-state: sender 5 has code; balances range from nothing to
/// plenty.
fn state(seed: u64) -> impl Fn(&Address) -> Result<Option<SenderState>, ()> + Copy {
    move |who: &Address| {
        let i = (0..SENDERS).find(|i| sender(*i) == *who);
        Ok(match i {
            None => None,
            Some(i) => {
                let balances = [
                    U256::ZERO,
                    U256::from(21_000u64 * 2 * BASE_FEE),
                    U256::from(10u64).pow(U256::from(18)),
                    U256::from(10u64).pow(U256::from(21)),
                    U256::from(500_000_000u64) * U256::from(3 * BASE_FEE),
                    U256::from(10u64).pow(U256::from(21)),
                ];
                Some(SenderState {
                    nonce: (seed >> (i * 2)) & 1,
                    balance: balances[i],
                    code_hash: (i == 5).then(|| B256::repeat_byte(0xcc)),
                })
            }
        })
    }
}

fn random_tx(rng: &mut Rng, next_nonce: &mut [u64; SENDERS]) -> PlanTx {
    let index = rng.below(SENDERS as u64) as usize;
    let from = sender(index);
    // Mostly the next nonce in order; sometimes a gap or a repeat.
    let nonce = match rng.below(6) {
        0 => next_nonce[index] + 1,
        1 => next_nonce[index].saturating_sub(1),
        _ => next_nonce[index],
    };
    next_nonce[index] = nonce + 1;
    let create = rng.below(8) == 0;
    let to = if create {
        None
    } else if rng.below(3) == 0 {
        Some(from)
    } else {
        Some(sender(rng.below(SENDERS as u64 + 2) as usize))
    };
    let gas_limit = rng.pick(&[
        12_000,
        20_999,
        21_000,
        53_000,
        100_000,
        16_777_216,
        170_000_000,
        200_000_000,
        480_000_000,
    ]);
    let fee_cap = rng.pick(&[BASE_FEE as u128 - 1, BASE_FEE as u128, 3 * BASE_FEE as u128]);
    let tip = match rng.below(4) {
        0 => None,
        1 => Some(fee_cap + 1),
        _ => Some(1),
    };
    let value = rng.pick(&[
        U256::ZERO,
        U256::from(1u64),
        U256::from(21_000u64 * BASE_FEE),
        U256::from(10u64).pow(U256::from(18)),
    ]);
    let input = match rng.below(3) {
        0 => Bytes::new(),
        1 => Bytes::from_static(&[0, 1, 2, 3]),
        _ => Bytes::from(vec![0xff; 600]),
    };
    PlanTx {
        sender: Ok(from),
        nonce,
        gas_limit,
        max_fee_per_gas: fee_cap,
        max_priority_fee_per_gas: tip,
        to,
        value,
        blob_hashes: 0,
        input,
        access_list: None,
        authorizations: 0,
    }
}

fn passes_vote_check(
    header: PlanHeader,
    txs: &[PlanTx],
    read: impl Fn(&Address) -> Result<Option<SenderState>, ()> + Copy,
) -> bool {
    match deferred_tx_plan(header, IntrinsicRules::ALL, txs) {
        Ok(plan) => check_sender_states(header.number, &plan, read) == Ok(()),
        Err(_) => false,
    }
}

#[test]
fn every_block_the_filter_builds_passes_the_pre_vote_check() {
    const SEEDS: u64 = 4_000;
    let (mut included_total, mut refused_total, mut gas_refusals) = (0usize, 0usize, 0usize);
    for seed in 0..SEEDS {
        let mut rng = Rng(seed);
        let read = state(seed);
        let header = PlanHeader {
            number: 7,
            gas_limit: rng.pick(&[480_000_000, 30_000_000, 100_000]),
            base_fee: Some(BASE_FEE),
        };
        let mut next_nonce: [u64; SENDERS] = std::array::from_fn(|i| (seed >> (i * 2)) & 1);
        let pool: Vec<PlanTx> = (0..rng.below(24) + 1)
            .map(|_| random_tx(&mut rng, &mut next_nonce))
            .collect();
        let mut filter = IncludabilityFilter::new(header, IntrinsicRules::ALL);
        let mut included: Vec<PlanTx> = Vec::new();
        for tx in &pool {
            match filter.admit(tx, read) {
                Ok(admitted) => {
                    filter.commit(admitted);
                    included.push(tx.clone());
                    assert!(
                        passes_vote_check(header, &included, read),
                        "seed {seed}: the filter admitted {tx:?} but the block fails the pre-vote check"
                    );
                }
                Err(Ok(())) => unreachable!("reads do not fail"),
                Err(Err(refusal)) => {
                    refused_total += 1;
                    if refusal.0.contains("exceeds its gas limit") {
                        gas_refusals += 1;
                    }
                    // Exact, not only safe: the refused transaction would
                    // make the block fail the check.
                    let mut with = included.clone();
                    with.push(tx.clone());
                    assert!(
                        !passes_vote_check(header, &with, read),
                        "seed {seed}: the filter refused {tx:?} ({}) but the check accepts it",
                        refusal.0
                    );
                }
            }
        }
        included_total += included.len();
    }
    // The generator reaches both outcomes and the gas-limit sum.
    assert!(included_total > 2_000, "{included_total} included");
    assert!(refused_total > 2_000, "{refused_total} refused");
    assert!(gas_refusals > 200, "{gas_refusals} gas-limit-sum refusals");
}

/// The coordinator's case: three transfers of gasLimit 170M (Σ 510M) on a
/// 480M block. The filter takes two; the check refuses all three.
#[test]
fn three_170m_transfers_fit_two_per_block() {
    let read = state(0);
    let header = PlanHeader {
        number: 7,
        gas_limit: 480_000_000,
        base_fee: Some(BASE_FEE),
    };
    let transfer = |i: usize| PlanTx {
        sender: Ok(sender(i)),
        nonce: 0,
        gas_limit: 170_000_000,
        max_fee_per_gas: BASE_FEE as u128,
        max_priority_fee_per_gas: Some(0),
        to: Some(sender(0)),
        value: U256::from(1u64),
        blob_hashes: 0,
        input: Bytes::new(),
        access_list: None,
        authorizations: 0,
    };
    // Senders 2, 3 and 5 is code; use 2, 3 and 4, all funded for 170M at
    // the base fee.
    let read_funded = move |who: &Address| -> Result<Option<SenderState>, ()> {
        let mut account = read(who)?;
        if let Some(account) = account.as_mut() {
            account.nonce = 0;
            account.balance = U256::from(10u64).pow(U256::from(21));
            account.code_hash = None;
        }
        Ok(account)
    };
    let txs = [transfer(2), transfer(3), transfer(4)];
    let mut filter = IncludabilityFilter::new(header, IntrinsicRules::ALL);
    let mut included = Vec::new();
    for tx in &txs {
        if let Ok(admitted) = filter.admit(tx, read_funded) {
            filter.commit(admitted);
            included.push(tx.clone());
        }
    }
    assert_eq!(included.len(), 2);
    assert!(passes_vote_check(header, &included, read_funded));
    let refusal = deferred_tx_plan(header, IntrinsicRules::ALL, &txs).unwrap_err();
    assert!(
        refusal.0.contains("block 7 exceeds its gas limit at tx 2"),
        "{refusal:?}"
    );
    // Exactly the block gas limit is includable.
    let full = PlanTx {
        gas_limit: 480_000_000,
        ..transfer(2)
    };
    assert!(passes_vote_check(
        header,
        std::slice::from_ref(&full),
        read_funded
    ));
    assert!(!passes_vote_check(
        header,
        &[full, transfer(3)],
        read_funded
    ));
}
