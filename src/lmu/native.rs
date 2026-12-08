//! Opt-in reader for Le Mans Ultimate's built-in shared memory.

use std::{
    cell::Cell,
    mem::{offset_of, size_of},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{FALSE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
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

use super::layout::{self, Generic, ScoringInfo, Telemetry, Vehicle};
use crate::{ReadResult, SimError, shm::SharedMemRegion};

/// Name of the native Windows mapping.
pub const MAPPING_NAME: &str = "LMU_Data";

/// Where the player is in the game UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LmuLocation {
    Menu,
    Loading,
    Monitor,
    OnTrack,
    Unknown(u8),
}

/// Scoring state of the current session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LmuNativeSession {
    /// SDK session number (0 test, 1–4 practice, 5–8 qualifying, 9 warmup, 10–13 race).
    pub id: i32,
    /// SDK game phase (e.g. 5 green flag, 6 full-course yellow, 9 paused).
    pub phase: u8,
    pub vehicles: usize,
}

/// Player sample published in the current telemetry update.
#[derive(Clone, Copy, Debug)]
pub struct LmuNativePlayer {
    pub id: i32,
    pub elapsed: f64,
    pub rpm: f64,
    /// Unfiltered accelerator input, from 0 to 1.
    pub throttle: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct LmuNativeFrame {
    pub game_version: i32,
    pub location: LmuLocation,
    pub session: Option<LmuNativeSession>,
    pub player: Option<LmuNativePlayer>,
    pub(super) telemetry_ready: bool,
}

/// Connection to the native mapping and update events in LMU 1.4.2.0 (x64).
pub struct LmuNativeConnection {
    process: OwnedHandle,
    hold: OwnedHandle,
    data: OwnedHandle,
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
            hold: open_event("LMU_Data_HoldEvent", PROCESS_SYNCHRONIZE)?,
            data: open_event("LMU_Data_DataEvent", PROCESS_SYNCHRONIZE)?,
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

    /// Wait for an update for up to the supplied number of milliseconds.
    ///
    /// An update can carry session state without fresh player telemetry.
    /// Drop and reconnect after a disconnected result.
    pub fn read_frame(&self, timeout_ms: u32) -> ReadResult<LmuNativeFrame> {
        if !self.game_running() {
            return ReadResult::Disconnected;
        }
        let start = Instant::now();
        let budget = Duration::from_millis(u64::from(timeout_ms.min(u32::MAX - 1)));
        // The SDK requires waiting on Hold before Data.
        for event in [&self.hold, &self.data] {
            let remaining = budget.saturating_sub(start.elapsed()).as_millis() as u32;
            match unsafe { WaitForSingleObject(event.as_raw_handle(), remaining) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT if self.game_running() => return ReadResult::NotReady,
                _ => return ReadResult::Disconnected,
            }
        }
        self.read_locked(|frame, _| frame)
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
            id: scoring.session,
            phase: scoring.phase,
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
    let player = if session.is_some() && location == LmuLocation::OnTrack && updated_telemetry {
        unsafe { read_player(ptr.add(layout::TELEMETRY_OFFSET)) }
    } else {
        None
    };

    LmuNativeFrame {
        game_version: generic.game_version,
        location,
        session,
        player,
        telemetry_ready,
    }
}

unsafe fn read_player(ptr: *const u8) -> Option<LmuNativePlayer> {
    let active = unsafe { ptr.add(offset_of!(Telemetry, active)).read() } as usize;
    let index = unsafe { ptr.add(offset_of!(Telemetry, player_index)).read() } as usize;
    let present = unsafe { ptr.add(offset_of!(Telemetry, player_present)).read() };
    if present != 1 || index >= active || active > layout::MAX_VEHICLES {
        return None;
    }
    let vehicle = unsafe {
        ptr.add(offset_of!(Telemetry, vehicles) + index * size_of::<Vehicle>())
            .cast::<Vehicle>()
            .read_unaligned()
    };
    Some(LmuNativePlayer {
        id: vehicle.id,
        elapsed: vehicle.elapsed,
        rpm: vehicle.rpm,
        throttle: vehicle.throttle,
    })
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

    #[test]
    fn player_samples_clear_in_menu_and_resume_in_new_session() {
        let active = Cell::new(SessionState::AwaitingUpdate);
        let mut bytes = vec![0u8; layout::MAPPING_SIZE];
        let event = offset_of!(Generic, events);
        let location = offset_of!(Generic, app) + offset_of!(layout::ApplicationState, location);
        let session = layout::SCORING_OFFSET + offset_of!(ScoringInfo, session);
        let count = layout::SCORING_OFFSET + offset_of!(ScoringInfo, vehicles);
        let telem = layout::TELEMETRY_OFFSET;
        let vehicle = telem + offset_of!(Telemetry, vehicles) + size_of::<Vehicle>();
        let throttle = vehicle + offset_of!(Vehicle, throttle);
        let rpm = vehicle + offset_of!(Vehicle, rpm);

        bytes[event..event + 4].copy_from_slice(&layout::UPDATE_TELEMETRY.to_le_bytes());
        // LMU 1.4.2 reports menu location even while driving.
        bytes[location] = 0;
        bytes[layout::SCORING_OFFSET + offset_of!(ScoringInfo, in_realtime)] = 1;
        bytes[count..count + 4].copy_from_slice(&12_i32.to_le_bytes());
        bytes[telem..telem + 3].copy_from_slice(&[2, 1, 1]);
        bytes[vehicle..vehicle + 4].copy_from_slice(&42_i32.to_le_bytes());
        bytes[throttle..throttle + 8].copy_from_slice(&0.75_f64.to_le_bytes());
        bytes[rpm..rpm + 8].copy_from_slice(&5000.0_f64.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        let player = frame.player.unwrap();
        assert_eq!(frame.location, LmuLocation::OnTrack);
        assert_eq!(frame.session.unwrap().vehicles, 12);
        assert_eq!((player.id, player.rpm, player.throttle), (42, 5000.0, 0.75));

        bytes[event..event + 4].copy_from_slice(&layout::END_SESSION.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert_eq!(frame.location, LmuLocation::Menu);
        assert!(frame.session.is_none());
        assert!(frame.player.is_none());

        bytes[session..session + 4].copy_from_slice(&5_i32.to_le_bytes());
        bytes[event..event + 4].fill(0);
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert!(frame.session.is_none());
        assert!(frame.player.is_none());

        bytes[event..event + 4].copy_from_slice(&layout::UPDATE_TELEMETRY.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert!(frame.session.is_none());
        assert!(frame.player.is_none());

        bytes[event..event + 4].copy_from_slice(&layout::START_SESSION.to_le_bytes());
        assert!(
            unsafe { read_update(bytes.as_ptr(), &active) }
                .session
                .is_none()
        );
        bytes[event..event + 4].copy_from_slice(&layout::UPDATE_TELEMETRY.to_le_bytes());
        bytes[vehicle..vehicle + 4].copy_from_slice(&43_i32.to_le_bytes());
        let frame = unsafe { read_update(bytes.as_ptr(), &active) };
        assert_eq!(frame.session.unwrap().id, 5);
        assert_eq!(frame.player.unwrap().id, 43);

        bytes[telem + offset_of!(Telemetry, player_index)] = 2;
        assert!(
            unsafe { read_update(bytes.as_ptr(), &active) }
                .player
                .is_none()
        );
    }
}
