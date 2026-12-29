# Devlog 329: Profile 1 takes its Osaka and Amsterdam times from the genesis

## Decision

A Profile-1 genesis used to require every fork field to be 0. Two times are now read from it:

- `shanghaiTime` = `cancunTime` = `pragueTime` = `osakaTime` = S, all four equal;
- `amsterdamTime` = T, with 0 <= S <= T.

Both are whole seconds and both stay required. With S = T = 0 the genesis hash, the config digest and every rule are what they
were. A block follows the rules of **its own header time**: Osaka from S, Amsterdam's execution set from T. This client runs no
block earlier than S: it neither builds, imports nor votes for one.

What belongs to the profile holds from block 0, whatever S and T are: the header's form, `slotNumber`, the mobile-registry root,
the deferred result, the write rules (no write of an unchanged value, no system-caller leaf), EIP-7928 and EIP-8282 off.

## Where it is read

| Place | What it does |
|---|---|
| `n42-chainspec` `Profile1Config`, `profile1_spec_of` | checks S and T; the chain spec keeps Shanghai to Osaka at 0, because they decide the header's and the body's form |
| `n42-chainspec` `check_profile1_block_time` | the refusal below S, used by the builder, the consensus adapter and the vote check |
| `n42-execution` `raise_to_amsterdam` | unchanged: raises an environment by the block's own time |
| `n42-consensus-service` `deferred_check` | `PlanHeader::amsterdam` selects the init code bound, the intrinsic gas, the floor and the 2^24 rule |
| `n42-node` builder | the same rules; a transaction Amsterdam's gas rules refuse leaves the pool once the block built is in Amsterdam |
| `n42-node` pool | judges by the time of the next block (`N42EvmConfig::judging_next_block`) |
| `n42-node` `profile1_write_rules` | no longer depends on the time |

## Alternative not taken

Moving the chain spec's forks to S would let reth's validators ask for another header form before S. The profile's header has one
form, so the spec keeps them at 0 and the genesis keeps the times as written.

## Tests

- `profile1_vectors::amsterdam_time_is_a_time`: what is taken and refused; the genesis header and the spec's forks do not move.
- `profile1_state_dim_builder::blocks_around_amsterdam_time`: the last block before T, the block at T and one after it, through
  the builder, the vote check and the import.
- `profile1_state_dim_builder::the_plan_takes_evm2s_gas_rules_on_both_sides_of_amsterdam_time`: the vote check's gas rules
  against evm2's own.
- `no_block_is_built_before_osaka_time`, `a_block_before_osaka_time_is_refused`.
