//! Facade connection backed by the game's built-in shared memory.

use std::{collections::HashMap, thread::sleep, time::Duration};

use super::{LmuFrame, native::LmuNativeConnection};
use crate::{ReadResult, SimError, TelemetryValue, VarMeta};

/// Live connection to Le Mans Ultimate's native shared memory.
pub struct LmuConnection {
    native: LmuNativeConnection,
}

impl LmuConnection {
    pub(crate) fn connect() -> Result<Self, SimError> {
        LmuNativeConnection::connect().map(|native| Self { native })
    }

    /// Read a snapshot after sleeping for `timeout_ms` milliseconds.
    ///
    /// Reuse a frame with [`read_frame_into`](Self::read_frame_into) on hot paths.
    pub fn read_frame(&self, timeout_ms: u32) -> ReadResult<Box<LmuFrame>> {
        self.read_snapshot(timeout_ms, |native, ptr| {
            let mut frame = LmuFrame::new_boxed();
            unsafe { super::native::fill_frame(native, ptr, &mut frame) };
            frame
        })
    }

    /// Read into a reusable buffer. A temporarily busy mapping returns
    /// [`ReadResult::NotReady`]. A closed game or session returns
    /// [`ReadResult::Disconnected`] and clears the valid vehicle count.
    pub fn read_frame_into(&self, out: &mut LmuFrame, timeout_ms: u32) -> ReadResult<()> {
        let result = self.read_snapshot(timeout_ms, |native, ptr| {
            unsafe { super::native::fill_frame(native, ptr, out) };
        });
        if matches!(result, ReadResult::Disconnected) {
            out.num_vehicles = 0;
            out.scoring_info = Default::default();
            out.extended = Default::default();
        }
        result
    }

    /// All player telemetry variables as a flat map.
    pub fn telemetry_snapshot(&self) -> HashMap<String, TelemetryValue> {
        match self.read_frame(0) {
            ReadResult::Frame(frame) => super::snapshot::build_snapshot(&frame),
            _ => HashMap::new(),
        }
    }

    /// Metadata for every field in the player telemetry snapshot.
    pub fn var_list_snapshot(&self) -> Vec<VarMeta> {
        super::snapshot::var_list_snapshot()
    }

    fn read_snapshot<T>(
        &self,
        timeout_ms: u32,
        read: impl FnOnce(super::native::LmuNativeFrame, *const u8) -> T,
    ) -> ReadResult<T> {
        if timeout_ms != 0 {
            sleep(Duration::from_millis(u64::from(timeout_ms)));
        }

        match self
            .native
            .read_locked(|frame, ptr| frame.session.map(|_| read(frame, ptr)))
        {
            ReadResult::Frame(Some(value)) => ReadResult::Frame(value),
            ReadResult::NotReady => ReadResult::NotReady,
            ReadResult::Frame(None) | ReadResult::Disconnected => ReadResult::Disconnected,
        }
    }
}
