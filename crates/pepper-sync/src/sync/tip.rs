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

// a source can close the mempool stream of a block some seconds before it reports that block as its tip
const REPETITION_INTERVALS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// A movement of the chain tip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TipMovement {
    /// The chain has blocks above the last tip.
    Advanced {
        /// Height of the new tip.
        to: BlockHeight,
    },
    /// A different block is at the height of the tip, so the chain below it can be different too.
    Replaced {
        /// Height of the tip.
        height: BlockHeight,
    },
}

/// The highest block that a source reported. Its height never decreases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChainTip(BlockId);

impl ChainTip {
    pub(crate) fn new(reported: BlockId) -> Self {
        Self(reported)
    }

    /// Takes the tip from a source and returns the change, if there is one.
    ///
    /// A lower height does not change the tip, because a source that is behind the others reports one. It can also
    /// be a re-org. Only the hash of the wallet block at that height can tell the two apart, and this type does not
    /// hold the wallet blocks.
    pub(crate) fn apply(&mut self, reported: BlockId) -> Option<TipMovement> {
        match reported.height.cmp(&self.0.height) {
            Ordering::Greater => {
                self.0 = reported;
                Some(TipMovement::Advanced {
                    to: reported.height,
                })
            }
            Ordering::Equal => {
                let replaced = matches!(
                    (self.0.hash, reported.hash),
                    (Some(known), Some(reported)) if known != reported
                );
                self.0.hash = reported.hash.or(self.0.hash);
                replaced.then_some(TipMovement::Replaced {
                    height: reported.height,
                })
            }
            Ordering::Less => None,
        }
    }
}

/// Requests the tip each time a mempool stream stops, and announces [`SyncEvent::TipMoved`] when it advanced.
///
/// A closed stream means that a block was mined. An unchanged tip is requested again after each of
/// [`REPETITION_INTERVALS`]. A failed stream gets one request.
/// Returns when `shutdown` is cancelled or the mempool monitor drops its sender.
pub(super) async fn follow_tip(
    sources: Arc<SourceSet>,
    policy: Policy,
    mut tip: ChainTip,
    mut terminations: mpsc::UnboundedReceiver<MempoolStreamTermination>,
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
            let movement = match reported {
                Ok(block_id) => tip.apply(block_id),
                Err(e) => {
                    tracing::warn!("Failed to fetch chain tip after mempool stream reset: {e}.");
                    None
                }
            };
            match movement {
                Some(TipMovement::Advanced { to }) => {
                    events.emit(SyncEvent::TipMoved { to });
                    break;
                }
                Some(TipMovement::Replaced { height }) => {
                    tracing::info!("The block at chain tip height {height} was replaced.");
                    break;
                }
                None => {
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
    fn lower_block_is_no_change() {
        let mut tip = ChainTip::new(block(100, Some(1)));

        assert_eq!(tip.apply(block(99, Some(9))), None);
        assert_eq!(tip, ChainTip::new(block(100, Some(1))));
    }

    #[test]
    fn different_hash_at_the_tip_height_replaces_the_tip() {
        let mut tip = ChainTip::new(block(100, Some(1)));
        let replaced = Some(TipMovement::Replaced {
            height: BlockHeight::from_u32(100),
        });

        assert_eq!(tip.apply(block(100, Some(2))), replaced);
        assert_eq!(tip.apply(block(100, Some(2))), None);
    }

    #[test]
    fn report_without_a_hash_does_not_hide_a_later_replacement() {
        let mut tip = ChainTip::new(block(100, Some(1)));

        assert_eq!(tip.apply(block(100, None)), None);
        assert_eq!(
            tip.apply(block(100, Some(2))),
            Some(TipMovement::Replaced {
                height: BlockHeight::from_u32(100),
            })
        );
    }

    #[test]
    fn first_hash_at_the_tip_height_is_no_change() {
        let mut tip = ChainTip::new(block(100, None));

        assert_eq!(tip.apply(block(100, Some(1))), None);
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
                let movement = tip.apply(reported);

                prop_assert_eq!(tip.0.height, before.0.height.max(reported.height));
                prop_assert_eq!(
                    movement == Some(TipMovement::Advanced { to: reported.height }),
                    reported.height > before.0.height
                );
                if let Some(TipMovement::Replaced { height }) = movement {
                    prop_assert_eq!(height, before.0.height);
                    prop_assert!(before.0.hash.is_some() && before.0.hash != tip.0.hash);
                }
                prop_assert_eq!(tip.apply(reported), None);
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

    /// Runs the task from a tip of height 100, for the tip replies and the stream terminations given.
    /// Returns the heights of the `TipMoved` events and the seconds from the start to each tip request.
    async fn follow(
        tips: impl IntoIterator<Item = Result<BlockId, SourceError>>,
        last_tip: BlockId,
        terminations: impl IntoIterator<Item = MempoolStreamTermination>,
    ) -> (Vec<u32>, Vec<u64>) {
        let start = Instant::now();
        let (source, sources) = scripted(tips, last_tip);
        let (termination_sender, termination_receiver) = mpsc::unbounded_channel();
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
        let instants = source.instants.lock().unwrap();

        (
            moved,
            instants
                .iter()
                .map(|instant| (*instant - start).as_secs())
                .collect(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn closed_stream_requests_the_tip_until_it_advances() {
        let behind = Ok(block(100, Some(1)));
        let (moved, instants) = follow(
            [behind.clone(), behind],
            block(101, Some(2)),
            [MempoolStreamTermination::Closed],
        )
        .await;

        assert_eq!(moved, [101]);
        assert_eq!(instants, [0, 1, 3]);
    }

    #[tokio::test(start_paused = true)]
    async fn closed_stream_stops_the_requests_after_the_last_interval() {
        let (moved, instants) =
            follow([], block(100, Some(1)), [MempoolStreamTermination::Closed]).await;

        assert_eq!(moved, [0u32; 0]);
        assert_eq!(instants, [0, 1, 3, 7, 15]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_stream_requests_the_tip_one_time() {
        let (moved, instants) =
            follow([], block(100, Some(1)), [MempoolStreamTermination::Failed]).await;

        assert_eq!(moved, [0u32; 0]);
        assert_eq!(instants, [0]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_tip_request_is_requested_again_after_a_closed_stream() {
        let (moved, instants) = follow(
            [Err(SourceError::Unavailable("down".into()))],
            block(101, Some(2)),
            [MempoolStreamTermination::Closed],
        )
        .await;

        assert_eq!(moved, [101]);
        assert_eq!(instants, [0, 1]);
    }

    // the sync run joins this task at its end, so a wait that ignores the shutdown holds each run for up to 15 seconds
    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_between_two_tip_requests() {
        let (source, sources) = scripted([], block(100, Some(1)));
        let (termination_sender, termination_receiver) = mpsc::unbounded_channel();
        let (events, _event_receiver) = SyncEmitter::new(16);
        let shutdown = CancellationToken::new();
        let follower = tokio::spawn(follow_tip(
            sources,
            Policy::Auto,
            ChainTip::new(block(100, Some(1))),
            termination_receiver,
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
