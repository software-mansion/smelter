use crate::prelude::*;

/// Item that can be buffered and synchronized by an [`InputSyncTrack`].
///
/// [`InputSyncTrack`]: super::InputSyncTrack
pub(crate) trait InputSyncItem {
    /// Presentation timestamp in the input time base. Does not have to start
    /// at zero; timestamps are mapped onto the output timeline when the item
    /// is read from a track ([`InputSyncItem::apply_anchor`]).
    fn pts(&self) -> Timestamp;

    /// Size of the payload in bytes, for bitrate stats.
    fn size(&self) -> usize;

    /// Maps all timestamps of the item (pts, and dts if present) onto the
    /// output timeline `anchor` describes. Called by the track when the item
    /// is read.
    fn apply_anchor(&mut self, anchor: TimestampOffset);
}

impl InputSyncItem for EncodedInputChunk {
    fn pts(&self) -> Timestamp {
        self.pts
    }

    fn size(&self) -> usize {
        self.data.len()
    }

    fn apply_anchor(&mut self, anchor: TimestampOffset) {
        self.pts = anchor.to_output_pts(self.pts);
        self.dts = self.dts.map(|dts| anchor.to_output_pts(dts));
    }
}
