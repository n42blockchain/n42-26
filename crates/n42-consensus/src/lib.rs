#![cfg_attr(
    test,
    allow(
        clippy::collapsible_if,
        clippy::needless_range_loop,
        clippy::unnecessary_literal_unwrap
    )
)]

mod adapter;
pub mod committed_head;
pub mod committee_pool;
pub mod error;
pub mod extra_data;
pub mod gov5_native_header;
pub mod gov5_rewards;
pub mod profile1_wire;
pub mod protocol;
mod receipt;
pub mod rotor;
pub mod validator;
pub mod void_views;
pub mod vote_log;
pub mod deferred_depth;
pub mod deferred_mismatch;
pub mod executed_fields;
pub mod vote_rules;

pub use adapter::{
    BLOCK_NOT_JUDGED,
    GOV5_HEADER_EXTRA_MAGIC, MAX_GOV5_HEADER_EXTRA_BYTES, MIN_GOV5_HEADER_EXTRA_BYTES,
    N42Consensus, N42HeaderProfile, N42HeaderProfileError, Profile1GateRefusal, Profile1HeaderCheck,
    Profile1HeaderGateError, ValidatorSetResolver, validate_gov5_h2_header, validate_gov5_header_extra, validate_gov5_interop_header,
    validate_gov5_replay_v2_header,
};
pub use committee_pool::{
    CommitteeLinkError, CommitteePoolConfig, CommitteePoolConfigError, CommitteePoolError,
    ConsensusEvidence as CommitteeConsensusEvidence, SimulatedCommitteePool, shared_committee_pool,
};
pub use error::ConsensusError as N42ConsensusError;
pub use deferred_mismatch::{
    DEFERRED_MISMATCH_TARGET, DEFERRED_MISMATCH_TOKEN, MismatchSite, ProposalContext,
    deferred_mismatch_lines, log_deferred_mismatch, note_proposal_context, proposal_context,
};
pub use executed_fields::{
    CarriedMismatch, ExecutedFields, ExecutedFieldsError, RestartError, carried_mismatch, executed_fields, record_carried_mismatch, require_head_result, install_executed_fields_log, install_executed_fields_log_pinned,
    is_applied_head, note_applied_head, remember_executed_child, remember_executed_fields, wait_for_executed_fields,
};
pub use gov5_native_header::{
    Gov5NativeHeader, Gov5NativeHeaderError, NativeHeaderBackend, cached_gov5_native_header_rlp,
    forget_withheld_gov5_native_header, gov5_native_header_rlp, gov5_native_header_withheld,
    install_native_header_backend, release_gov5_native_header, remember_gov5_native_header,
    remember_withheld_gov5_native_header, servable_gov5_native_header_rlp,
    remembered_gov5_native_header, remembered_profile1_header, stored_profile1_header,
};
pub use gov5_rewards::{
    Gov5Reward, Gov5RewardError, check_profile1_reward_withdrawals, gov5_dev_reward_withdrawals,
    gov5_dev_rewards, gov5_native_rewards_root, gov5_rewards_to_withdrawals,
    gov5_withdrawals_to_rewards,
};
pub use protocol::quorum::{
    validator_changes_hash, verify_commit_qc, verify_commit_qc_with_profile, verify_qc, verify_tc,
};
pub use protocol::log_own_signature;
pub use protocol::state_machine::{AuthenticatedConsensusMessage, FUTURE_VIEW_WINDOW};
pub use protocol::{
    ConsensusEngine, ConsensusEvent, EngineOutput, EquivocationKind, EquivocationProof,
    EntryCertificate, JoinCertificate, ProposeRefusal, QcAdoption, RejoinEntry, RestartView, RestartViewSource, SignedMessage, ViewEntryStart,
    ViewTimerAnchor, ViewTiming, FLOOR_HELP, NEW_DIRECTORY_HELP, RESTORE_MARKER_UNWRITTEN, RESTORED_QC_FAILED, SIGNED_ELSEWHERE, START_OVER_HELP, OwnBlocks, OwnKeyHalt, OwnKind, OwnSigned,
    waiting_for_a_commit,
};
pub use profile1_wire::{
    profile1_block_wire_length, profile1_block_wire_length_of, profile1_sealed_block_wire_length,
};
pub use receipt::{gov5_native_receipt_rlp, gov5_native_receipts_root};
pub use validator::{
    DEFAULT_MAX_HISTORICAL_EPOCHS, EpochAdvance, EpochManager, LeaderSelector,
    MAX_HISTORICAL_EPOCHS_LIMIT,
    LEADER_TENURE_ENV, LeaderSchedule, LeaderScheduleError, MAX_CERTIFIED_VIEW, certifiable_view, ROTATE_ON_TIMEOUT_ENV,
    ResolvedLeaderSchedule, ValidatorSet, install_leader_schedule, leader_index, leader_schedule,
    leader_tenure, view_after_tc,
};
pub use vote_log::{
    BlockDurability, DurableLockExt, NoopVoteLog, RestoredLockExt, VOTE_FLOOR_UNKNOWN,
    OwnViewRecord, VoteLogWriter,
};
pub use vote_rules::VoteRules;
