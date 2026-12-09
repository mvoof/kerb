//! Reader for Le Mans Ultimate's built-in shared memory.

use std::{
    cell::Cell,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicI32, Ordering},
};

use windows_sys::Win32::{
    Foundation::{FALSE, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Memory::{FILE_MAP_READ, FILE_MAP_WRITE},
        Threading::{
            EVENT_MODIFY_STATE, OpenEventW, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent,
            WaitForSingleObject,
        },
    },
};

use crate::lmu::structs::layout::{self, Generic, ScoringInfo};
use crate::{ReadResult, SimError, shm::SharedMemRegion};

/// Name of the native Windows mapping.
const MAPPING_NAME: &str = "LMU_Data";

/// Where the player is in the game UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::lmu) enum LmuLocation {
    Menu,
    Loading,
    Monitor,
    OnTrack,
    Unknown(u8),
}

/// Scoring state of the current session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::lmu) struct LmuNativeSession {
    pub vehicles: usize,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::lmu) struct LmuNativeFrame {
    pub game_version: i32,
    pub location: LmuLocation,
    pub session: Option<LmuNativeSession>,
    pub(in crate::lmu) telemetry_ready: bool,
}

/// Connection to the native mapping and its lock in LMU 1.4.2.0 (x64).
pub(in crate::lmu) struct LmuNativeConnection {
    process: OwnedHandle,
    lock_event: OwnedHandle,
    lock: SharedMemRegion,
    mapping: SharedMemRegion,
    session_state: Cell<SessionState>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    AwaitingUpdate,
    Scoring,
    Telemetry,
    Ended,
}

impl LmuNativeConnection {
    pub fn connect() -> Result<Self, SimError> {
        let conn = Self {
            process: open_game_process()?,
            lock_event: open_event("LMU_SharedMemoryLockEvent", EVENT_MODIFY_STATE)?,
            lock: SharedMemRegion::open_view(
                "LMU_SharedMemoryLockData",
                FILE_MAP_WRITE,
                size_of::<[i32; 2]>(),
            )
            .map_err(SimError::NotConnected)?,
            mapping: SharedMemRegion::open_view(MAPPING_NAME, FILE_MAP_READ, layout::MAPPING_SIZE)
                .map_err(SimError::NotConnected)?,
            session_state: Cell::new(SessionState::AwaitingUpdate),
        };
        if conn.game_running() {
            Ok(conn)
        } else {
            Err(SimError::NotConnected("LMU exited during connect".into()))
        }
    }

    pub(super) fn read_locked<T>(
        &self,
        read: impl FnOnce(LmuNativeFrame, &[u8]) -> T,
    ) -> ReadResult<T> {
        if !self.game_running() {
            return ReadResult::Disconnected;
        }
        let Some(guard) = self.try_lock() else {
            return if self.game_running() {
                ReadResult::NotReady
            } else {
                ReadResult::Disconnected
            };
        };
        let ptr = self.mapping.as_ptr();
        let frame = unsafe { read_update(ptr, &self.session_state) };
        // SAFETY: The mapping covers MAPPING_SIZE bytes and the SDK lock
        // excludes writes for the duration of the callback.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, layout::MAPPING_SIZE) };
        let value = read(frame, bytes);
        drop(guard);

        if self.game_running() {
            ReadResult::Frame(value)
        } else {
            ReadResult::Disconnected
        }
    }

    fn game_running(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    fn try_lock(&self) -> Option<LockGuard<'_>> {
        // SDK LockData contains two naturally aligned Win32 LONGs.
        let ptr = self.lock.as_ptr().cast_mut().cast::<AtomicI32>();
        let (waiters, busy) = unsafe { (&*ptr, &*ptr.add(1)) };
        // SDK TryLockSpin. A bounded attempt keeps the reader responsive if
        // the producer exits or stops while holding the lock.
        for _ in 0..1000 {
            if busy
                .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Some(LockGuard {
                    waiters,
                    busy,
                    event: &self.lock_event,
                });
            }
            std::hint::spin_loop();
        }
        None
    }
}

struct LockGuard<'a> {
    waiters: &'a AtomicI32,
    busy: &'a AtomicI32,
    event: &'a OwnedHandle,
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        self.busy.swap(0, Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) > 0 {
            unsafe { SetEvent(self.event.as_raw_handle()) };
        }
    }
}

/// The pointer covers a complete native mapping held under the SDK lock.
unsafe fn read_update(ptr: *const u8, session_state: &Cell<SessionState>) -> LmuNativeFrame {
    let (generic, scoring) = unsafe {
        (
            ptr.cast::<Generic>().read_unaligned(),
            ptr.add(layout::SCORING_OFFSET)
                .cast::<ScoringInfo>()
                .read_unaligned(),
        )
    };
    let events = generic.events;
    let count = scoring.vehicles;
    let ended = [layout::END_SESSION, layout::UNLOAD, layout::EXIT]
        .iter()
        .any(|event| events.contains(event));
    let updated_telemetry = events.contains(&layout::UPDATE_TELEMETRY);
    let updated_scoring = events.contains(&layout::UPDATE_SCORING);
    let started = events.contains(&layout::START_SESSION);
    let loaded = events.contains(&layout::LOAD);
    let valid_count = (1..=layout::MAX_VEHICLES as i32).contains(&count);
    let loading = generic.app.location == 1 || (loaded && !started && !updated_scoring);
    // Updates can still refer to the outgoing session after its end event.
    let state = match session_state.get() {
        _ if ended => SessionState::Ended,
        _ if loading => SessionState::AwaitingUpdate,
        _ if started || loaded => SessionState::AwaitingUpdate,
        state => state,
    };
    let state = match state {
        SessionState::Ended => state,
        _ if loading || !valid_count => SessionState::AwaitingUpdate,
        _ if updated_telemetry => SessionState::Telemetry,
        SessionState::AwaitingUpdate if updated_scoring => SessionState::Scoring,
        _ => state,
    };
    session_state.set(state);
    let telemetry_ready = state == SessionState::Telemetry;
    let session = matches!(state, SessionState::Scoring | SessionState::Telemetry).then_some(
        LmuNativeSession {
            vehicles: count as usize,
        },
    );

    // LMU 1.4.2 can leave mOptionsLocation at zero even while driving.
    let location = match (session.is_some(), scoring.in_realtime, generic.app.location) {
        (true, 1, _) => LmuLocation::OnTrack,
        (true, _, _) => LmuLocation::Monitor,
        (false, _, _) if loading => LmuLocation::Loading,
        (false, _, 0 | 2 | 3) => LmuLocation::Menu,
        (false, _, other) => LmuLocation::Unknown(other),
    };
    LmuNativeFrame {
        game_version: generic.game_version,
        location,
        session,
        telemetry_ready,
    }
}

fn open_event(name: &str, access: u32) -> Result<OwnedHandle, SimError> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let handle = unsafe { OpenEventW(access, FALSE, wide.as_ptr()) };
    own_handle(handle, name)
}

fn open_game_process() -> Result<OwnedHandle, SimError> {
    let snapshot = own_handle(
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) },
        "process snapshot",
    )?;
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != FALSE {
        let len = entry
            .szExeFile
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(entry.szExeFile.len());
        if String::from_utf16_lossy(&entry.szExeFile[..len])
            .eq_ignore_ascii_case("Le Mans Ultimate.exe")
        {
            let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, FALSE, entry.th32ProcessID) };
            return own_handle(process, "Le Mans Ultimate.exe");
        }
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(SimError::NotConnected(
        "Le Mans Ultimate.exe is not running".into(),
    ))
}

fn own_handle(handle: HANDLE, name: &str) -> Result<OwnedHandle, SimError> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        let error = std::io::Error::last_os_error();
        Err(SimError::NotConnected(format!("{name}: {error}")))
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn telemetry_clears_in_menu_and_resumes_in_new_session() {
        let active = Cell::new(SessionState::AwaitingUpdate);
        let mut bytes = vec![0u8; layout::MAPPING_SIZE];
        let event = offset_of!(Generic, events);
        let location = offset_of!(Generic, app) + offset_of!(layout::ApplicationState, location);
        let session = layout::SCORING_OFFSET + offset_of!(ScoringInfo, session);
        let count = layout::SCORING_OFFSET + offset_of!(ScoringInfo, vehicles);
        bytes[event..event + 4].copy_from_slice(&layout::UPDATE_TELEMETRY.to_le_bytes());
        // LMU 1.4.2 reports menu location even while driving.
        bytes[location] = 0;
        bytes[layout::SCORING_OFFSET + offset_of!(ScoringInfo, in_realtime)] = 1;
        bytes[count..count + 4].copy_from_slice(&12_i32.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert_eq!(frame.location, LmuLocation::OnTrack);
        assert_eq!(frame.session.unwrap().vehicles, 12);
        assert!(frame.telemetry_ready);

        bytes[event..event + 4].copy_from_slice(&layout::END_SESSION.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert_eq!(frame.location, LmuLocation::Menu);
        assert!(frame.session.is_none());
        assert!(!frame.telemetry_ready);

        bytes[session..session + 4].copy_from_slice(&5_i32.to_le_bytes());
        bytes[event..event + 4].fill(0);
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert!(frame.session.is_none());
        assert!(!frame.telemetry_ready);

        bytes[event..event + 4].copy_from_slice(&layout::UPDATE_TELEMETRY.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert!(frame.session.is_none());
        assert!(!frame.telemetry_ready);

        bytes[event..event + 4].copy_from_slice(&layout::START_SESSION.to_le_bytes());
        assert!(
            unsafe { read_update(bytes.as_ptr(), &active) }
                .session
                .is_none()
        );
        bytes[event..event + 4].copy_from_slice(&layout::UPDATE_TELEMETRY.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert_eq!(frame.session.unwrap().vehicles, 12);
        assert!(frame.telemetry_ready);
    }
}
