//! The chain tip that the sources report, and the task that keeps it current during a sync run.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use chain_router::{SourceSet, chain::BlockId};
use zcash_protocol::consensus::BlockHeight;

use crate::client::Policy;
use crate::events::{SyncEmitter, SyncEvent};

use super::MempoolStreamTermination;

pub(super) const REPETITION_INTERVALS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// How a block that a source reported as its tip compares with the known tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TipComparison {
    /// The same block, or no hash to compare.
    Unchanged,
    /// The chain has blocks above the known tip.
    Advanced {
        /// Height of the new tip.
        to: BlockHeight,
    },
    /// A different block is at the height of the known tip.
    Replaced {
        /// The block of the source.
        reported: BlockId,
    },
    /// The block is below the known tip, which stays as it is. A source that is behind the others reports such a
    /// block, and so does a source after a re-org.
    Behind {
        /// The block of the source.
        reported: BlockId,
    },
}

/// The highest block that a source reported. Its height never decreases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChainTip(BlockId);

impl ChainTip {
    pub(crate) fn new(reported: BlockId) -> Self {
        Self(reported)
    }

    /// Takes the tip from a source and returns how it compares with the known tip.
    ///
    /// A lower block does not change the tip. Only the wallet block at that height can tell a source that is behind
    /// from a re-org, and this type does not hold the wallet blocks.
    pub(crate) fn apply(&mut self, reported: BlockId) -> TipComparison {
        match reported.height.cmp(&self.0.height) {
            Ordering::Greater => {
                self.0 = reported;
                TipComparison::Advanced {
                    to: reported.height,
                }
            }
            Ordering::Equal => {
                let replaced = matches!(
                    (self.0.hash, reported.hash),
                    (Some(known), Some(reported)) if known != reported
                );
                self.0.hash = reported.hash.or(self.0.hash);
                if replaced {
                    TipComparison::Replaced { reported }
                } else {
                    TipComparison::Unchanged
                }
            }
            Ordering::Less => TipComparison::Behind { reported },
        }
    }
}

/// Requests the tip each time a mempool stream stops, and announces [`SyncEvent::TipMoved`] when it advanced.
///
/// A closed stream means that a block was mined, so an unchanged tip is requested again after each of
/// [`REPETITION_INTERVALS`]. A failed stream gets one request.
/// A block that replaced the tip or is below it goes to `reported_block_sender`, for the comparison with the wallet
/// block at its height.
/// Returns when `shutdown` is cancelled or the mempool monitor drops its sender.
pub(super) async fn follow_tip(
    sources: Arc<SourceSet>,
    policy: Policy,
    mut tip: ChainTip,
    mut terminations: mpsc::UnboundedReceiver<MempoolStreamTermination>,
    reported_block_sender: mpsc::UnboundedSender<BlockId>,
    events: SyncEmitter,
    shutdown: CancellationToken,
) {
    loop {
        let termination = tokio::select! {
            termination = terminations.recv() => match termination {
                Some(termination) => termination,
                None => return,
            },
            _ = shutdown.cancelled() => return,
        };
        let mut intervals = match termination {
            MempoolStreamTermination::Closed => REPETITION_INTERVALS.iter(),
            MempoolStreamTermination::Failed => [].iter(),
        };

        loop {
            let reported = tokio::select! {
                reported = sources.tip() => policy.admit(reported),
                _ = shutdown.cancelled() => return,
            };
            let comparison = match reported {
                Ok(block_id) => tip.apply(block_id),
                Err(e) => {
                    tracing::warn!("Failed to fetch chain tip after mempool stream reset: {e}.");
                    TipComparison::Unchanged
                }
            };
            match comparison {
                TipComparison::Advanced { to } => {
                    events.emit(SyncEvent::TipMoved { to });
                    break;
                }
                TipComparison::Replaced { reported } => {
                    let _ignore_error = reported_block_sender.send(reported);
                    break;
                }
                TipComparison::Behind { reported } => {
                    let _ignore_error = reported_block_sender.send(reported);
                }
                TipComparison::Unchanged => (),
            }
            let Some(interval) = intervals.next() else {
                break;
            };
            tokio::select! {
                _ = tokio::time::sleep(*interval) => (),
                _ = shutdown.cancelled() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use chain_router::chain::BlockHash;
    use chain_router::{
        BoxFuture, ChainSource, Integrity, Request, Response, SourceError, SourceInfo,
        TransportInfo,
    };
    use proptest::prelude::*;
    use tokio::time::Instant;

    use super::*;

    fn block(height: u32, hash: Option<u8>) -> BlockId {
        BlockId {
            height: BlockHeight::from_u32(height),
            hash: hash.map(|tag| BlockHash([tag; 32])),
        }
    }

    #[test]
    fn lower_block_leaves_the_tip_and_is_returned_for_the_wallet_comparison() {
        let mut tip = ChainTip::new(block(100, Some(1)));
        let reported = block(99, Some(9));

        assert_eq!(tip.apply(reported), TipComparison::Behind { reported });
        assert_eq!(tip, ChainTip::new(block(100, Some(1))));
    }

    #[test]
    fn different_hash_at_the_tip_height_replaces_the_tip() {
        let mut tip = ChainTip::new(block(100, Some(1)));
        let reported = block(100, Some(2));

        assert_eq!(tip.apply(reported), TipComparison::Replaced { reported });
        assert_eq!(tip.apply(reported), TipComparison::Unchanged);
    }

    #[test]
    fn report_without_a_hash_does_not_hide_a_later_replacement() {
        let mut tip = ChainTip::new(block(100, Some(1)));
        let reported = block(100, Some(2));

        assert_eq!(tip.apply(block(100, None)), TipComparison::Unchanged);
        assert_eq!(tip.apply(reported), TipComparison::Replaced { reported });
    }

    #[test]
    fn first_hash_at_the_tip_height_is_no_replacement() {
        let mut tip = ChainTip::new(block(100, None));

        assert_eq!(tip.apply(block(100, Some(1))), TipComparison::Unchanged);
        assert_eq!(tip, ChainTip::new(block(100, Some(1))));
    }

    proptest! {
        #[test]
        fn tip_follows_the_highest_report(
            reports in prop::collection::vec((0u32..8, prop::option::of(0u8..3)), 1..60)
        ) {
            let mut tip = ChainTip::new(block(0, None));
            for (height, hash) in reports {
                let before = tip;
                let reported = block(height, hash);
                let comparison = tip.apply(reported);

                prop_assert_eq!(tip.0.height, before.0.height.max(reported.height));
                prop_assert_eq!(
                    comparison == TipComparison::Advanced { to: reported.height },
                    reported.height > before.0.height
                );
                prop_assert_eq!(
                    comparison == TipComparison::Behind { reported },
                    reported.height < before.0.height
                );
                if comparison == (TipComparison::Replaced { reported }) {
                    prop_assert_eq!(reported.height, before.0.height);
                    prop_assert!(before.0.hash.is_some() && before.0.hash != tip.0.hash);
                }
                if reported.height >= before.0.height {
                    prop_assert_eq!(tip.apply(reported), TipComparison::Unchanged);
                }
            }
        }
    }

    struct Scripted {
        info: SourceInfo,
        tips: Mutex<VecDeque<Result<BlockId, SourceError>>>,
        last_tip: BlockId,
        instants: Mutex<Vec<Instant>>,
    }

    impl ChainSource for Scripted {
        fn info(&self) -> &SourceInfo {
            &self.info
        }

        fn execute(&self, _request: Request) -> BoxFuture<'_, Result<Response, SourceError>> {
            Box::pin(async move {
                self.instants.lock().unwrap().push(Instant::now());
                self.tips
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Ok(self.last_tip))
                    .map(Response::Tip)
            })
        }
    }

    fn scripted(
        tips: impl IntoIterator<Item = Result<BlockId, SourceError>>,
        last_tip: BlockId,
    ) -> (Arc<Scripted>, Arc<SourceSet>) {
        let source = Arc::new(Scripted {
            info: SourceInfo::new("scripted", Integrity::Assumed, TransportInfo::direct()),
            tips: Mutex::new(tips.into_iter().collect()),
            last_tip,
            instants: Mutex::new(Vec::new()),
        });
        let sources = SourceSet::new(
            vec![source.clone()],
            Arc::new(chain_router::Failover::default()),
        );

        (source, Arc::new(sources))
    }

    /// What the task did from a tip of height 100.
    struct Followed {
        /// Heights of the `TipMoved` events.
        moved: Vec<u32>,
        /// Blocks sent for the comparison with the wallet.
        reported_blocks: Vec<BlockId>,
        /// Seconds from the start to each tip request.
        instants: Vec<u64>,
    }

    async fn follow(
        tips: impl IntoIterator<Item = Result<BlockId, SourceError>>,
        last_tip: BlockId,
        terminations: impl IntoIterator<Item = MempoolStreamTermination>,
    ) -> Followed {
        let start = Instant::now();
        let (source, sources) = scripted(tips, last_tip);
        let (termination_sender, termination_receiver) = mpsc::unbounded_channel();
        let (reported_block_sender, mut reported_block_receiver) = mpsc::unbounded_channel();
        let (events, mut event_receiver) = SyncEmitter::new(16);
        for termination in terminations {
            termination_sender.send(termination).unwrap();
        }
        drop(termination_sender);

        let follower = follow_tip(
            sources,
            Policy::Auto,
            ChainTip::new(block(100, Some(1))),
            termination_receiver,
            reported_block_sender,
            events,
            CancellationToken::new(),
        );
        tokio::time::timeout(Duration::from_secs(3600), follower)
            .await
            .expect("the task ends when the terminations end");

        let mut moved = Vec::new();
        while let Ok(event) = event_receiver.try_recv() {
            match event.event {
                SyncEvent::TipMoved { to } => moved.push(u32::from(to)),
                event => panic!("unexpected event: {event:?}"),
            }
        }
        let mut reported_blocks = Vec::new();
        while let Ok(reported) = reported_block_receiver.try_recv() {
            reported_blocks.push(reported);
        }
        let instants = source.instants.lock().unwrap();

        Followed {
            moved,
            reported_blocks,
            instants: instants
                .iter()
                .map(|instant| (*instant - start).as_secs())
                .collect(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn closed_stream_requests_the_tip_until_it_advances() {
        let behind = Ok(block(100, Some(1)));
        let followed = follow(
            [behind.clone(), behind],
            block(101, Some(2)),
            [MempoolStreamTermination::Closed],
        )
        .await;

        assert_eq!(followed.moved, [101]);
        assert_eq!(followed.instants, [0, 1, 3]);
        assert_eq!(followed.reported_blocks, []);
    }

    #[tokio::test(start_paused = true)]
    async fn closed_stream_stops_the_requests_after_the_last_interval() {
        let followed = follow([], block(100, Some(1)), [MempoolStreamTermination::Closed]).await;

        assert_eq!(followed.moved, [0u32; 0]);
        assert_eq!(followed.instants, [0, 1, 3, 7, 15]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_stream_requests_the_tip_one_time() {
        let followed = follow([], block(100, Some(1)), [MempoolStreamTermination::Failed]).await;

        assert_eq!(followed.moved, [0u32; 0]);
        assert_eq!(followed.instants, [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_tip_request_is_requested_again_after_a_closed_stream() {
        let followed = follow(
            [Err(SourceError::Unavailable("down".into()))],
            block(101, Some(2)),
            [MempoolStreamTermination::Closed],
        )
        .await;

        assert_eq!(followed.moved, [101]);
        assert_eq!(followed.instants, [0, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn block_below_the_tip_and_block_that_replaced_it_go_to_the_wallet_comparison() {
        let below = block(98, Some(7));
        let replacement = block(100, Some(2));
        let followed = follow([Ok(below)], replacement, [MempoolStreamTermination::Closed]).await;

        assert_eq!(followed.reported_blocks, [below, replacement]);
        assert_eq!(followed.moved, [0u32; 0]);
        assert_eq!(followed.instants, [0, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_between_two_tip_requests() {
        let (source, sources) = scripted([], block(100, Some(1)));
        let (termination_sender, termination_receiver) = mpsc::unbounded_channel();
        let (reported_block_sender, _reported_block_receiver) = mpsc::unbounded_channel();
        let (events, _event_receiver) = SyncEmitter::new(16);
        let shutdown = CancellationToken::new();
        let follower = tokio::spawn(follow_tip(
            sources,
            Policy::Auto,
            ChainTip::new(block(100, Some(1))),
            termination_receiver,
            reported_block_sender,
            events,
            shutdown.clone(),
        ));
        termination_sender
            .send(MempoolStreamTermination::Closed)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let cancelled = Instant::now();

        shutdown.cancel();
        follower.await.unwrap();

        assert_eq!(cancelled.elapsed(), Duration::ZERO);
        assert_eq!(source.instants.lock().unwrap().len(), 1);
    }
}
