//! Takes up the void views of the chain at a start: the files and the store are held against
//! them, the value is written, and only then is it in force.

use crate::cp1_anchor::Cp1Anchor;
use alloy_consensus::Header;
use alloy_primitives::{B256, keccak256};
use n42_chainspec::profile1::Profile1Header;
use n42_consensus_service::block_journal::BlockJournal;
use n42_consensus_service::native_header_store::NativeHeaderStore;
use n42_consensus_service::persistence::{self, ConsensusSnapshot};
use n42_consensus_service::void_views::{self, AtStart, Stored};
use reth_provider::{BlockHashReader, BlockNumReader, HeaderProvider};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

/// How many heights of the native headers are read: those of a bundle.
const HEADER_HEIGHTS: u64 = 1024;

pub struct VoidStart {
    pub start: AtStart,
    pub data_dir: PathBuf,
    pub vote_log_path: PathBuf,
    pub snapshot: Option<ConsensusSnapshot>,
    pub native_headers: Option<Arc<NativeHeaderStore>>,
    pub block_journal: Option<Arc<BlockJournal>>,
}

impl VoidStart {
    pub fn begin<P>(&self, provider: &P) -> Result<(), String>
    where
        P: BlockNumReader + BlockHashReader + HeaderProvider<Header = Header>,
    {
        let AtStart { range, new } = self.start;
        let refused = |what: String| {
            format!(
                "void views {range}: {what}. Nothing was changed here; start in a new directory"
            )
        };
        if let Some(found) = self.first_void_thing()? {
            return Err(refused(found));
        }
        let head = self.hold_against_store(provider).map_err(refused)?;
        if new {
            void_views::store(&self.vote_log_path, &range)
                .map_err(|error| format!("the void views cannot be written: {error}"))?;
        }
        n42_consensus::void_views::set(range)
            .map_err(|held| format!("the void views {held} are in force already"))?;
        if matches!(head, void_views::Head::Checked | void_views::Head::Below) {
            n42_consensus::void_views::note_head_checked();
        }
        if let Some(line) = head.line(&range) {
            info!(target: "n42::cli", "{line}");
        }
        info!(
            target: "n42::cli",
            "void views {} to {} after head {}:{:#x}",
            range.after + 1,
            range.through,
            range.number,
            range.hash
        );
        Ok(())
    }

    /// A certificate, a vote or a journalled block of a void view in the files.
    fn first_void_thing(&self) -> Result<Option<String>, String> {
        let range = &self.start.range;
        let found = void_views::first_in_files(range, &self.vote_log_path, self.snapshot.as_ref())?;
        if found.is_some() {
            return Ok(found);
        }
        let Some(journal) = &self.block_journal else {
            return Ok(None);
        };
        let records = journal
            .records()
            .map_err(|error| format!("the block journal is unreadable: {error}"))?;
        for record in records {
            let header = record.native_header.as_deref().map(Profile1Header::decode);
            let view = match header {
                Some(Ok(header)) => header.extra().map(|extra| extra.view).ok(),
                _ => None,
            };
            let view = view.unwrap_or(record.view);
            let found = void_views::first_void(range, [("a block in the block journal", view)]);
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    fn hold_against_store<P>(&self, provider: &P) -> Result<void_views::Head, String>
    where
        P: BlockNumReader + BlockHashReader + HeaderProvider<Header = Header>,
    {
        let said = |error: reth_provider::ProviderError| error.to_string();
        let anchor = Cp1Anchor::read(&self.data_dir).map_err(|error| error.to_string())?;
        // Below the head of an import the store has no real headers, but for those of the
        // bundle.
        let first = anchor.as_ref().map_or(0, |anchor| anchor.pivot_number);
        let mut bundle: Vec<(u64, B256, Header)> = Vec::new();
        if let Some(store) = self.native_headers.as_ref().filter(|_| first > 0) {
            let headers = store
                .top_headers(HEADER_HEIGHTS)
                .map_err(|error| error.to_string())?;
            for (number, rlp) in headers.into_iter().filter(|(number, _)| *number < first) {
                let header = Profile1Header::decode(&rlp)
                    .map_err(|error| format!("a stored native header does not decode: {error}"))?;
                bundle.push((number, keccak256(&rlp), header.header));
            }
        }
        let canonical = |number: u64| -> Result<Option<(B256, Header)>, String> {
            if number < first {
                let of = bundle.iter().find(|(at, ..)| *at == number);
                return Ok(of.map(|(_, hash, header)| (*hash, header.clone())));
            }
            let hash = provider.block_hash(number).map_err(said)?;
            let header = provider.header_by_number(number).map_err(said)?;
            Ok(hash.zip(header))
        };
        let marker = persistence::load_committed_head(&self.vote_log_path)
            .map_err(|error| error.to_string())?;
        let saved = (self.snapshot.as_ref()).map(|saved| saved.last_committed_qc.clone());
        let commits = marker.into_iter().chain(saved);
        let stored = Stored {
            tip: provider
                .last_block_number()
                .map_err(said)?
                .max(provider.best_block_number().map_err(said)?),
            canonical: &canonical,
            lowest: (bundle.iter().map(|(number, ..)| *number).min()).unwrap_or(first),
            anchor: anchor.map(|of| {
                (
                    of.anchor_block_number,
                    of.anchor_block_hash,
                    of.anchor_qc_view,
                )
            }),
            commits: commits.map(|qc| (qc.block_hash, qc.view)).collect(),
        };
        void_views::hold_against_chain(&self.start.range, &stored, self.start.new)
    }
}

/// Ends the node when something it read shows that the setting names a wrong view for the
/// start head.
pub async fn watch() {
    let mut second = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        second.tick().await;
        if let Some(view) = n42_consensus::void_views::wrong_head_found() {
            n42_consensus::void_views::stop_on_wrong_head(view);
        }
    }
}
