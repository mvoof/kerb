//! Facade connection backed by the game's built-in shared memory.

use std::{collections::HashMap, thread::sleep, time::Duration};

pub(super) mod native;

use super::LmuFrame;
use crate::{ReadResult, SimError, TelemetryValue, VarMeta};
use native::{LmuNativeConnection, LmuNativeFrame};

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
        self.read_snapshot(timeout_ms, |native, bytes| {
            let mut frame = LmuFrame::new_boxed();
            super::frame::fill_frame(native, bytes, &mut frame);
            frame
        })
    }

    /// Read into a reusable buffer. Native buffers grow on demand.
    /// A temporarily busy mapping returns
    /// [`ReadResult::NotReady`]. A closed game or session returns
    /// [`ReadResult::Disconnected`] and clears the valid vehicle count.
    pub fn read_frame_into(&self, out: &mut LmuFrame, timeout_ms: u32) -> ReadResult<()> {
        let result = self.read_snapshot(timeout_ms, |native, bytes| {
            super::frame::fill_frame(native, bytes, out);
        });
        clear_disconnected_frame(out, result)
    }

    /// Read native metadata while connected, including in the main menu.
    /// Vehicle and scoring data are cleared outside a session.
    pub fn read_native_frame_into(&self, out: &mut LmuFrame, timeout_ms: u32) -> ReadResult<()> {
        wait_before_read(timeout_ms);
        let result = self.native.read_locked(|native, bytes| {
            super::frame::fill_frame(native, bytes, out);
        });
        clear_disconnected_frame(out, result)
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
        read: impl FnOnce(LmuNativeFrame, &[u8]) -> T,
    ) -> ReadResult<T> {
        wait_before_read(timeout_ms);

        match self
            .native
            .read_locked(|frame, bytes| frame.session.map(|_| read(frame, bytes)))
        {
            ReadResult::Frame(Some(value)) => ReadResult::Frame(value),
            ReadResult::NotReady => ReadResult::NotReady,
            ReadResult::Frame(None) | ReadResult::Disconnected => ReadResult::Disconnected,
        }
    }
}

fn wait_before_read(timeout_ms: u32) {
    if timeout_ms != 0 {
        sleep(Duration::from_millis(u64::from(timeout_ms)));
    }
}

fn clear_disconnected_frame(out: &mut LmuFrame, result: ReadResult<()>) -> ReadResult<()> {
    if matches!(result, ReadResult::Disconnected) {
        out.num_vehicles = 0;
        out.scoring_info = Default::default();
        out.extended = Default::default();
        out.native = None;
    }
    result
}
