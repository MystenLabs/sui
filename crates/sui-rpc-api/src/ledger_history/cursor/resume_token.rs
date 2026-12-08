// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The opaque `resume_token` of the `sui.rpc.v2beta` checkpoint parts streams.

use anyhow::bail;
use anyhow::ensure;
use bytes::Bytes;
use prost::Message as _;

use super::proto::sui::rpc::cursor::v1 as grpc;
use crate::ledger_history::query_options::Ordering;
use grpc::checkpoint_stream_resume_token::Continuation;

/// Where the next part of a checkpoint starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartPosition {
    /// The next part starts with the transaction at checkpoint-local index `index`.
    Transaction { index: u64 },
    /// The next part continues the events of the transaction at `transaction_index`, from
    /// `next_event_index`.
    Events {
        transaction_index: u64,
        next_event_index: u32,
    },
    /// The next part continues the objects of the transaction at `transaction_index`, in
    /// (`object_id`, `version`) order, from `next_object_index`.
    Objects {
        transaction_index: u64,
        next_object_index: u32,
    },
}

impl PartPosition {
    /// The checkpoint-local index of the transaction the part starts with or continues.
    pub fn transaction_index(&self) -> u64 {
        match *self {
            Self::Transaction { index } => index,
            Self::Events {
                transaction_index, ..
            }
            | Self::Objects {
                transaction_index, ..
            } => transaction_index,
        }
    }
}

/// The next part of a checkpoint to send: its `part_index` and where it starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PartCursor {
    pub next_part_index: u32,
    pub position: PartPosition,
}

impl PartCursor {
    /// The start of a checkpoint: part 0, at its first transaction.
    pub const START: Self = Self {
        next_part_index: 0,
        position: PartPosition::Transaction { index: 0 },
    };

    pub fn is_start(&self) -> bool {
        *self == Self::START
    }
}

/// Where a resumed checkpoint parts stream continues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResumePoint {
    /// At the start of `checkpoint`.
    Start { checkpoint: u64 },
    /// Partway through `checkpoint`, at `cursor`, which is never [`PartCursor::START`].
    Partway { checkpoint: u64, cursor: PartCursor },
    /// After checkpoint 0 of a descending stream: nothing is left to read.
    Exhausted,
}

impl ResumePoint {
    /// The checkpoint the stream continues in, `None` once it is exhausted.
    pub fn checkpoint(&self) -> Option<u64> {
        match self {
            Self::Start { checkpoint } | Self::Partway { checkpoint, .. } => Some(*checkpoint),
            Self::Exhausted => None,
        }
    }

    /// The next part to send in [`Self::checkpoint`].
    pub fn cursor(&self) -> PartCursor {
        match self {
            Self::Partway { cursor, .. } => *cursor,
            Self::Start { .. } | Self::Exhausted => PartCursor::START,
        }
    }

    /// The start of the checkpoint after `checkpoint` in `ordering`.
    pub fn after_checkpoint(checkpoint: u64, ordering: Ordering) -> Self {
        match ordering {
            Ordering::Ascending => Self::Start {
                checkpoint: checkpoint.saturating_add(1),
            },
            Ordering::Descending => match checkpoint.checked_sub(1) {
                Some(checkpoint) => Self::Start { checkpoint },
                None => Self::Exhausted,
            },
        }
    }
}

/// A checkpoint parts stream's `resume_token`: where a frame left off, in the direction of the
/// stream that minted it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResumeToken {
    pub ordering: Ordering,
    pub point: ResumePoint,
}

impl ResumeToken {
    pub fn encode(&self) -> Bytes {
        grpc::CheckpointStreamResumeToken::from(self)
            .encode_to_vec()
            .into()
    }

    /// Decodes a token and checks that it names a point a stream can have left off at.
    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        Self::try_from(grpc::CheckpointStreamResumeToken::decode(bytes)?)
    }
}

impl From<&ResumeToken> for grpc::CheckpointStreamResumeToken {
    fn from(token: &ResumeToken) -> Self {
        let ordering = match token.ordering {
            Ordering::Ascending => grpc::CheckpointStreamOrdering::Ascending,
            Ordering::Descending => grpc::CheckpointStreamOrdering::Descending,
        };
        let (checkpoint, exhausted) = match token.point.checkpoint() {
            Some(checkpoint) => (checkpoint, false),
            None => (0, true),
        };
        let cursor = token.point.cursor();
        let (transaction_index, continuation) = match cursor.position {
            PartPosition::Transaction { index } => (index, None),
            PartPosition::Events {
                transaction_index,
                next_event_index,
            } => (
                transaction_index,
                Some(Continuation::NextEventIndex(next_event_index)),
            ),
            PartPosition::Objects {
                transaction_index,
                next_object_index,
            } => (
                transaction_index,
                Some(Continuation::NextObjectIndex(next_object_index)),
            ),
        };
        Self {
            ordering: ordering as i32,
            checkpoint,
            next_part_index: cursor.next_part_index,
            exhausted,
            transaction_index,
            continuation,
        }
    }
}

impl TryFrom<grpc::CheckpointStreamResumeToken> for ResumeToken {
    type Error = anyhow::Error;

    fn try_from(proto: grpc::CheckpointStreamResumeToken) -> anyhow::Result<Self> {
        let ordering = match grpc::CheckpointStreamOrdering::try_from(proto.ordering) {
            Ok(grpc::CheckpointStreamOrdering::Ascending) => Ordering::Ascending,
            Ok(grpc::CheckpointStreamOrdering::Descending) => Ordering::Descending,
            Ok(grpc::CheckpointStreamOrdering::Unspecified) | Err(_) => {
                bail!("unknown ordering: {}", proto.ordering)
            }
        };
        let transaction_index = proto.transaction_index;
        let position = match proto.continuation {
            None => PartPosition::Transaction {
                index: transaction_index,
            },
            Some(Continuation::NextEventIndex(next_event_index)) => PartPosition::Events {
                transaction_index,
                next_event_index,
            },
            Some(Continuation::NextObjectIndex(next_object_index)) => PartPosition::Objects {
                transaction_index,
                next_object_index,
            },
        };
        let cursor = PartCursor {
            next_part_index: proto.next_part_index,
            position,
        };
        // Part 0 starts at the first transaction, and every later part starts past it.
        ensure!(
            (cursor.next_part_index == 0) == (cursor.position == PartCursor::START.position),
            "part {} cannot start at {:?}",
            cursor.next_part_index,
            cursor.position,
        );
        // A part after `u32::MAX - 1` would have no index to send it with.
        ensure!(
            cursor.next_part_index < u32::MAX,
            "part index {} is out of range",
            cursor.next_part_index,
        );
        let point = if proto.exhausted {
            ensure!(
                ordering == Ordering::Descending && proto.checkpoint == 0 && cursor.is_start(),
                "only a descending token at the start of checkpoint 0 can be exhausted",
            );
            ResumePoint::Exhausted
        } else if cursor.is_start() {
            ResumePoint::Start {
                checkpoint: proto.checkpoint,
            }
        } else {
            ResumePoint::Partway {
                checkpoint: proto.checkpoint,
                cursor,
            }
        };
        Ok(Self { ordering, point })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ledger_history::cursor::CursorToken;
    use crate::ledger_history::cursor::Position;

    fn proto(
        ordering: grpc::CheckpointStreamOrdering,
        checkpoint: u64,
        next_part_index: u32,
        exhausted: bool,
        transaction_index: u64,
        continuation: Option<Continuation>,
    ) -> Vec<u8> {
        grpc::CheckpointStreamResumeToken {
            ordering: ordering as i32,
            checkpoint,
            next_part_index,
            exhausted,
            transaction_index,
            continuation,
        }
        .encode_to_vec()
    }

    #[test]
    fn roundtrips_every_resume_point() {
        for token in [
            ResumeToken {
                ordering: Ordering::Ascending,
                point: ResumePoint::Start { checkpoint: 0 },
            },
            ResumeToken {
                ordering: Ordering::Descending,
                point: ResumePoint::Start { checkpoint: 42 },
            },
            ResumeToken {
                ordering: Ordering::Descending,
                point: ResumePoint::Exhausted,
            },
            ResumeToken {
                ordering: Ordering::Ascending,
                point: ResumePoint::Partway {
                    checkpoint: 7,
                    cursor: PartCursor {
                        next_part_index: 1,
                        position: PartPosition::Transaction { index: 500 },
                    },
                },
            },
            ResumeToken {
                ordering: Ordering::Ascending,
                point: ResumePoint::Partway {
                    checkpoint: 7,
                    cursor: PartCursor {
                        next_part_index: 2,
                        position: PartPosition::Events {
                            transaction_index: 0,
                            next_event_index: 0,
                        },
                    },
                },
            },
            ResumeToken {
                ordering: Ordering::Descending,
                point: ResumePoint::Partway {
                    checkpoint: 7,
                    cursor: PartCursor {
                        next_part_index: u32::MAX - 1,
                        position: PartPosition::Objects {
                            transaction_index: 3,
                            next_object_index: 9,
                        },
                    },
                },
            },
            ResumeToken {
                ordering: Ordering::Ascending,
                point: ResumePoint::Partway {
                    checkpoint: 7,
                    cursor: PartCursor {
                        next_part_index: 1,
                        position: PartPosition::Objects {
                            transaction_index: 0,
                            next_object_index: 0,
                        },
                    },
                },
            },
        ] {
            let bytes = token.encode();
            assert_eq!(ResumeToken::decode(&bytes).unwrap(), token);
        }
    }

    #[test]
    fn rejects_malformed_tokens() {
        use grpc::CheckpointStreamOrdering::*;
        for (case, bytes) in [
            ("garbage", vec![0xff, 0xff, 0xff]),
            ("empty", Vec::new()),
            (
                "unspecified ordering",
                proto(Unspecified, 1, 0, false, 0, None),
            ),
            (
                "part 0 past the first transaction",
                proto(Ascending, 1, 0, false, 3, None),
            ),
            (
                "part 0 continuing events",
                proto(
                    Ascending,
                    1,
                    0,
                    false,
                    0,
                    Some(Continuation::NextEventIndex(0)),
                ),
            ),
            (
                "later part at the first transaction",
                proto(Ascending, 1, 2, false, 0, None),
            ),
            (
                "part index past the last",
                proto(Ascending, 1, u32::MAX, false, 3, None),
            ),
            ("exhausted ascending", proto(Ascending, 0, 0, true, 0, None)),
            (
                "exhausted at a later checkpoint",
                proto(Descending, 5, 0, true, 0, None),
            ),
            ("exhausted partway", proto(Descending, 0, 1, true, 4, None)),
        ] {
            assert!(ResumeToken::decode(&bytes).is_err(), "{case}");
        }

        let mut unknown_ordering = grpc::CheckpointStreamResumeToken::decode(
            proto(Ascending, 1, 0, false, 0, None).as_slice(),
        )
        .unwrap();
        unknown_ordering.ordering = 7;
        assert!(ResumeToken::decode(&unknown_ordering.encode_to_vec()).is_err());
    }

    /// A ledger-history cursor is not a resume token: its fields start past this message's
    /// ordering, so it decodes with no ordering.
    #[test]
    fn rejects_cursor_tokens() {
        let cursor = CursorToken::boundary(Position::Checkpoints { checkpoint: 9 }).encode();
        assert!(ResumeToken::decode(&cursor).is_err());
    }

    /// A resume token is not a ledger-history cursor, so it cannot be passed as `after` or
    /// `before` to a listing.
    #[test]
    fn resume_tokens_are_not_cursor_tokens() {
        let partway = |next_part_index, position| ResumePoint::Partway {
            checkpoint: 9,
            cursor: PartCursor {
                next_part_index,
                position,
            },
        };
        for point in [
            ResumePoint::Start { checkpoint: 9 },
            partway(1, PartPosition::Transaction { index: 1 }),
            partway(1, PartPosition::Transaction { index: 2 }),
            partway(
                1,
                PartPosition::Events {
                    transaction_index: 1,
                    next_event_index: 0,
                },
            ),
            partway(
                1,
                PartPosition::Objects {
                    transaction_index: 2,
                    next_object_index: 3,
                },
            ),
        ] {
            let token = ResumeToken {
                ordering: Ordering::Ascending,
                point,
            };
            assert!(
                CursorToken::decode(&token.encode()).is_err(),
                "{point:?} decoded as a cursor"
            );
        }
    }

    #[test]
    fn after_checkpoint_follows_the_ordering() {
        assert_eq!(
            ResumePoint::after_checkpoint(9, Ordering::Ascending),
            ResumePoint::Start { checkpoint: 10 }
        );
        assert_eq!(
            ResumePoint::after_checkpoint(9, Ordering::Descending),
            ResumePoint::Start { checkpoint: 8 }
        );
        assert_eq!(
            ResumePoint::after_checkpoint(0, Ordering::Descending),
            ResumePoint::Exhausted
        );
    }
}
