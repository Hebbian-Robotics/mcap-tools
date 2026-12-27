//! Ordered `JointState` payloads for callers that need both raw and numeric access.
use super::{ReadError, Recording, Result};
use crate::messages::joint_state::supports_schema;

/// A channel snapshot. Numeric decoding is deferred so raw messages and
/// timestamps remain accessible even when an individual payload is malformed.
#[derive(Default)]
pub struct JointStateChannel {
    log_times: Vec<u64>,
    publish_times: Vec<u64>,
    payloads: Vec<Vec<u8>>,
}

impl JointStateChannel {
    #[must_use]
    pub fn log_times(&self) -> &[u64] {
        &self.log_times
    }

    #[must_use]
    pub fn publish_times(&self) -> &[u64] {
        &self.publish_times
    }

    #[must_use]
    pub fn payloads(&self) -> &[Vec<u8>] {
        &self.payloads
    }
}

impl Recording {
    /// Collect a standard ROS 2 `JointState` channel in `[start_ns, end_ns)`.
    /// An absent end includes the last possible u64 timestamp. Nonstandard
    /// channels return None so a caller can choose a dynamic decoder.
    pub fn joint_state_channel(
        self,
        channel_id: u16,
        start_ns: u64,
        end_ns: Option<u64>,
    ) -> Result<Option<JointStateChannel>> {
        let channel = self
            .summary()
            .channels
            .get(&channel_id)
            .ok_or(ReadError::Invalid("unknown channel id"))?;
        if channel.message_encoding != "cdr"
            || !channel.schema.as_ref().is_some_and(|schema| {
                schema.encoding == "ros2msg" && supports_schema(&schema.name, &schema.data)
            })
        {
            return Ok(None);
        }

        let mut snapshot = JointStateChannel::default();
        if end_ns.is_some_and(|end| end <= start_ns) {
            return Ok(Some(snapshot));
        }
        let last = end_ns.map_or(u64::MAX, |end| end - 1);
        let mut reader = self.channel(channel_id, start_ns..=last)?;
        while let Some((header, payload)) = reader.next_message()? {
            snapshot.log_times.push(header.log_time);
            snapshot.publish_times.push(header.publish_time);
            snapshot.payloads.push(payload);
        }
        Ok(Some(snapshot))
    }
}
