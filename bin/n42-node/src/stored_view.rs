//! The highest view stored by this node, for the operator vote floor of a
//! start without a vote record (devlog-294, V14-1 item 5).
//!
//! The execution layer keeps canonical headers only, and a sibling below the
//! head can name a higher view. So every durable place that holds a header, a
//! block or a certificate for a block counts:
//!
//! - the chain database: the tip's header;
//! - `native_headers.store` (Profile 1): all headers of the top
//!   [`HEADER_HEIGHTS`] heights, siblings included;
//! - `blocks.journal`: every journalled block, by its header and by the view it
//!   was journalled in;
//! - certificates: `consensus_state.json` (lock and last CommitQC),
//!   `locked_qc.bin`, `committed_head.bin`, and the QC (or the TC's high QC) of
//!   `view_entry.bin`. A QC's view is at or above its block's header view.
//!
//! The bundle's own bound (`q + 2`, `check_cp1_vote_floor`) is separate.

use alloy_consensus::Header;
use n42_chainspec::profile1::Profile1Header;
use n42_consensus::{EntryCertificate, Gov5NativeHeader};
use n42_consensus_service::block_journal::BlockJournal;
use n42_consensus_service::native_header_store::NativeHeaderStore;
use n42_consensus_service::persistence::{self, ConsensusSnapshot};
use n42_consensus_service::view_entry::load_view_entry;
use n42_network::gov5_header_view;
use reth_provider::{BlockNumReader, HeaderProvider};
use std::path::Path;

/// How many heights of `native_headers.store` are read (as gov5 does).
const HEADER_HEIGHTS: u64 = 1024;

/// The durable places beside the chain database.
pub struct StoredFiles<'a> {
    /// `locked_qc.bin`, `committed_head.bin` and `view_entry.bin` are beside it.
    pub vote_log_path: &'a Path,
    pub native_headers: Option<&'a NativeHeaderStore>,
    pub block_journal: Option<&'a BlockJournal>,
    pub snapshot: Option<&'a ConsensusSnapshot>,
}

/// The highest view stored anywhere, `None` when nothing above genesis is
/// stored. Header views are read from the extra data, never derived from the
/// number. A header that is missing, unreadable or carries no view is an error.
pub fn highest_stored_view<P>(provider: &P, files: &StoredFiles<'_>) -> Result<Option<u64>, String>
where
    P: BlockNumReader + HeaderProvider<Header = Header>,
{
    let error = |error: reth_provider::ProviderError| error.to_string();
    // The block journal may have been replayed above the database's own tip.
    // Views rise along a chain, so the tip carries the highest canonical one.
    let tip = provider
        .last_block_number()
        .map_err(error)?
        .max(provider.best_block_number().map_err(error)?);
    let canonical = view_at_tip(tip, || provider.header_by_number(tip).map_err(error))?;
    Ok(canonical.max(highest_view_in_files(files)?))
}

fn view_at_tip(
    tip: u64,
    header: impl FnOnce() -> Result<Option<Header>, String>,
) -> Result<Option<u64>, String> {
    if tip == 0 {
        return Ok(None);
    }
    let header = header()
        .map_err(|error| format!("header {tip} is unreadable: {error}"))?
        .ok_or_else(|| format!("header {tip} is missing"))?;
    header_view(&header).map(Some)
}

fn header_view(header: &Header) -> Result<u64, String> {
    gov5_header_view(header)
        .map_err(|error| format!("header {} carries no view: {error}", header.number))
}

/// The view of a stored native header, in the Profile-1 or the gov5 encoding.
fn native_view(rlp: &[u8]) -> Result<u64, String> {
    if let Ok(native) = Profile1Header::decode(rlp) {
        return header_view(&native.header);
    }
    let native = Gov5NativeHeader::decode(rlp)
        .map_err(|error| format!("a stored native header does not decode: {error}"))?;
    header_view(&native.header)
}

fn highest_view_in_files(files: &StoredFiles<'_>) -> Result<Option<u64>, String> {
    let mut views = Vec::new();
    if let Some(store) = files.native_headers {
        let headers = store
            .top_headers(HEADER_HEIGHTS)
            .map_err(|error| error.to_string())?;
        for (number, rlp) in headers {
            if number > 0 {
                views.push(native_view(&rlp)?);
            }
        }
    }
    if let Some(journal) = files.block_journal {
        let records = journal
            .records()
            .map_err(|error| format!("the block journal is unreadable: {error}"))?;
        for record in records {
            views.push(record.view);
            if let Some(rlp) = record.native_header.as_deref() {
                views.push(native_view(rlp)?);
            }
        }
    }
    let lock = persistence::load_durable_lock(files.vote_log_path)
        .map_err(|error| format!("the durable lock is unreadable: {error}"))?;
    let committed =
        persistence::load_committed_head(files.vote_log_path).map_err(|error| error.to_string())?;
    let entry = match load_view_entry(files.vote_log_path).certificate() {
        Some(EntryCertificate::Qc(qc)) => Some(qc),
        Some(EntryCertificate::Tc(tc)) => Some(tc.high_qc),
        Some(EntryCertificate::Jc(_)) | None => None,
    };
    let snapshot = files
        .snapshot
        .into_iter()
        .flat_map(|snapshot| [snapshot.locked_qc.view, snapshot.last_committed_qc.view]);
    let certified = [lock, committed, entry]
        .into_iter()
        .flatten()
        .map(|qc| qc.view)
        .chain(snapshot);
    // The genesis QC (view 0) names no stored block.
    views.extend(certified.filter(|view| *view > 0));
    Ok(views.into_iter().max())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use n42_consensus::VoteLogWriter;
    use n42_consensus_service::persistence::{
        FileVoteLog, JournalState, classify_journal, encode_committed_head,
        refuse_floor_below_stored_view,
    };
    use n42_primitives::consensus::{QuorumCertificate, TimeoutCertificate};

    fn header(number: u64, extra: Vec<u8>) -> Header {
        Header {
            number,
            extra_data: extra.into(),
            ..Default::default()
        }
    }

    fn qc(view: u64) -> QuorumCertificate {
        QuorumCertificate {
            view,
            block_hash: B256::repeat_byte(view as u8),
            ..QuorumCertificate::genesis()
        }
    }

    #[test]
    fn the_view_comes_from_the_extra_data_and_a_bad_tip_is_an_error() {
        assert_eq!(view_at_tip(0, || panic!("not read")), Ok(None));
        // View 40 at height 7: timeouts leave gaps.
        let h2 = header(7, n42_network::gov5_header_extra(40, &[]));
        assert_eq!(view_at_tip(7, || Ok(Some(h2))), Ok(Some(40)));
        for (stored, reason) in [
            (Ok(Some(header(7, Vec::new()))), "carries no view"),
            (Ok(Some(header(7, b"N42H\x01".to_vec()))), "carries no view"),
            (Ok(None), "is missing"),
            (Err("disk".to_owned()), "is unreadable: disk"),
        ] {
            let error = view_at_tip(7, || stored).unwrap_err();
            assert!(error.contains(&format!("header 7 {reason}")), "{error}");
        }
    }

    /// Every file counts by itself, and a sibling below the top counts too.
    #[test]
    fn every_durable_place_counts() {
        type Fill = fn(&Path);
        let native = |number: u64, view: u64| {
            let header = Profile1Header {
                header: Header {
                    base_fee_per_gas: Some(0),
                    withdrawals_root: Some(B256::ZERO),
                    blob_gas_used: Some(0),
                    excess_blob_gas: Some(0),
                    parent_beacon_block_root: Some(B256::ZERO),
                    requests_hash: Some(B256::ZERO),
                    block_access_list_hash: Some(B256::ZERO),
                    slot_number: Some(number),
                    ..header(number, n42_network::gov5_header_extra(view, &[]))
                },
                mobile_registry_root: B256::ZERO,
            };
            header.encode()
        };
        let places: [(&str, u64, Fill); 4] = [
            ("nothing", 0, |_| ()),
            ("locked_qc.bin", 21, |path| {
                let log = FileVoteLog::open(path.to_owned()).unwrap();
                log.record_lock_ext(&qc(21), None).unwrap();
            }),
            ("committed_head.bin", 22, |path| {
                let bytes = encode_committed_head(&qc(22)).unwrap();
                std::fs::write(persistence::committed_head_path(path), bytes).unwrap();
            }),
            ("view_entry.bin", 23, |path| {
                let tc = TimeoutCertificate {
                    view: 30,
                    aggregate_signature: qc(23).aggregate_signature,
                    signers: Default::default(),
                    high_qc: qc(23),
                };
                let log = FileVoteLog::open(path.to_owned()).unwrap();
                log.record_view_entry(&EntryCertificate::Tc(Box::new(tc)))
                    .unwrap();
            }),
        ];
        for (place, view, fill) in places {
            let dir = tempfile::tempdir().unwrap();
            let vote_log_path = dir.path().join("vote_log.bin");
            fill(&vote_log_path);
            let files = StoredFiles {
                vote_log_path: &vote_log_path,
                native_headers: None,
                block_journal: None,
                snapshot: None,
            };
            let expected = (view > 0).then_some(view);
            assert_eq!(highest_view_in_files(&files), Ok(expected), "{place}");
        }

        let dir = tempfile::tempdir().unwrap();
        let vote_log_path = dir.path().join("vote_log.bin");
        let (store, _) = NativeHeaderStore::open(dir.path().join("h.store")).unwrap();
        // Block 6 of view 50 lost against block 6 of view 45; the chain went on.
        for (number, view) in [(5, 44), (6, 50), (6, 45), (7, 46)] {
            store.append(number, &native(number, view)).unwrap();
        }
        let mut files = StoredFiles {
            vote_log_path: &vote_log_path,
            native_headers: Some(&store),
            block_journal: None,
            snapshot: None,
        };
        assert_eq!(highest_view_in_files(&files), Ok(Some(50)));
        store.append(8, b"no header").unwrap();
        assert!(highest_view_in_files(&files).is_err());

        let (journal, _) = BlockJournal::open(dir.path().join("blocks.journal")).unwrap();
        journal_block(&journal, 60);
        files.native_headers = None;
        files.block_journal = Some(&journal);
        assert_eq!(highest_view_in_files(&files), Ok(Some(60)));
    }

    /// A block of `view` on genesis, made durable as an R2 vote does it.
    fn journal_block(journal: &BlockJournal, view: u64) {
        use alloy_rpc_types_engine::{ExecutionData, ExecutionPayload, ExecutionPayloadSidecar};
        let block = alloy_consensus::Block::<alloy_consensus::TxEnvelope>::uncle(header(
            1,
            n42_network::gov5_header_extra(view, &[]),
        ));
        let hash = block.header.hash_slow();
        let (payload, _) = ExecutionPayload::from_block_unchecked(hash, &block);
        let data = ExecutionData::new(payload, ExecutionPayloadSidecar::none());
        let genesis = block.header.parent_hash;
        journal.set_persisted_chain(std::sync::Arc::new(
            n42_consensus_service::block_journal::FnPersistedChain::new(
                || Some(0),
                move |number: u64| (number == 0).then_some(genesis),
            ),
        ));
        journal.stage_execution(hash, view, 1, &data);
        journal.ensure_durable(hash).unwrap();
        assert!(journal.is_durable(&hash));
    }

    /// The record is lost, the node starts once without a floor (that leaves
    /// an abstention in the new log), then the old script starts it with 0.
    #[test]
    fn an_abstention_is_no_vote_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_vote_floor(n42_consensus::VOTE_FLOOR_UNKNOWN)
            .unwrap();
        log.record_timeout(41).unwrap();
        let journal = classify_journal(&path).unwrap();
        assert!(matches!(journal, JournalState::Present(_)));
        let check = |floor| {
            refuse_floor_below_stored_view(&path, journal, Some(floor), true, || Ok(Some(40)))
        };
        assert!(check(0).is_err());
        check(41).unwrap();
    }
}
