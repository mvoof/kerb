use std::collections::HashMap;
use std::thread::sleep;
use std::time::Duration;
use windows_sys::Win32::Foundation::{CloseHandle, FALSE, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{OpenEventW, WaitForSingleObject};

use crate::connection::ReadResult;
use crate::iracing::structs::{IRSDK_MAX_BUFS, VarType, irsdk_header, irsdk_varHeader};
use crate::types::TelemetryValue;

const SYNCHRONIZE: u32 = 0x00100000;

const SHM_MEM_MAP_FILE: &str = "Local\\IRSDKMemMapFileName";
const SHM_DATA_VALID_EVENT: &str = "Local\\IRSDKDataValidEventName";

/// Decode a null-terminated cp1252 byte array into a Rust `String`.
/// Variable metadata uses fixed-size, null-padded cp1252 buffers.
fn parse_c_str(bytes: &[u8]) -> String {
    let len = bytes.iter().position(|&x| x == 0).unwrap_or(bytes.len());
    crate::decode_cp1252(&bytes[..len])
}

/// How far into the session YAML the encoding marker is searched for. The
/// marker sits on the second line, so this is generous.
const UTF8_MARKER_SCAN_LEN: usize = 256;

/// The marker iRacing writes into `WeekendInfo` when `irsdkUTF8SessionString=1`.
const UTF8_MARKER: &[u8] = b"Encoding: UTF8";

/// Whether the session YAML is UTF-8 rather than the default iso-8859-1.
///
/// The sim announces UTF-8 in the YAML header itself (`WeekendInfo: Encoding:
/// UTF8`), so the answer travels with the very bytes being decoded. That
/// matters: the alternative signal, the `irsdkUTF8SessionStr` telemetry
/// variable, lives in the telemetry buffer and reads as absent until the first
/// tick arrives — which would misdecode the session string on every call made
/// before then.
fn session_yaml_is_utf8(data: &[u8]) -> bool {
    let head = &data[..data.len().min(UTF8_MARKER_SCAN_LEN)];

    head.windows(UTF8_MARKER.len()).any(|w| w == UTF8_MARKER)
}

/// Live connection to the iRacing telemetry service via Win32 shared memory.
///
/// Holds the shared-memory region, an optional data-ready event used for
/// efficient frame-synchronised waiting, and the parsed variable header table.
///
/// # Threading
///
/// Not [`Send`] — and this is a deliberate API contract, not an oversight:
/// the struct holds raw shared-memory pointers, a Win32 event `HANDLE`, and a
/// `RefCell` session cache. Create and use the connection on a single thread;
/// for GUI apps spawn a dedicated telemetry `std::thread` that owns the
/// connection and sends normalized data out through channels or events.
pub struct IRsdkConnection {
    shm: crate::shm::SharedMemRegion,
    h_event: HANDLE,
    pub(crate) vars: HashMap<String, irsdk_varHeader>,
    cached_session: std::cell::RefCell<Option<(i32, crate::iracing::session::IracingSession)>>,
    pub(crate) offsets: crate::iracing::types::IracingOffsets,
}

impl IRsdkConnection {
    /// Create a mock connection for unit testing and benchmarking.
    #[doc(hidden)]
    pub unsafe fn new_mock(
        view_address: *mut std::ffi::c_void,
        vars: HashMap<String, irsdk_varHeader>,
    ) -> Self {
        let offsets = crate::iracing::types::IracingOffsets::resolve(&vars);
        Self {
            shm: unsafe { crate::shm::SharedMemRegion::new_mock(view_address) },
            h_event: 0 as _,
            vars,
            cached_session: std::cell::RefCell::new(None),
            offsets,
        }
    }

    /// Open the iRacing shared-memory region and parse the variable header table.
    /// Returns `Err` if the sim is not running or the header is invalid.
    #[doc(hidden)]
    pub fn connect() -> Result<Self, crate::error::SimError> {
        let shm = crate::shm::SharedMemRegion::open(SHM_MEM_MAP_FILE)
            .map_err(crate::error::SimError::NotConnected)?;

        let shared_mem = shm.as_ptr();

        unsafe {
            let header = std::ptr::read_unaligned(shared_mem as *const irsdk_header);

            let event_name: Vec<u16> = SHM_DATA_VALID_EVENT
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            let h_event = OpenEventW(SYNCHRONIZE, FALSE, event_name.as_ptr());

            if header.ver <= 0 || header.ver > 10 || header.num_vars <= 0 {
                if !h_event.is_null() {
                    CloseHandle(h_event);
                }

                return Err(crate::error::SimError::InvalidHeader(format!(
                    "Invalid iRacing telemetry header (ver={}, num_vars={})",
                    header.ver, header.num_vars
                )));
            }

            let shm_size = 32 * 1024 * 1024usize; // 32 MB — upper bound for iRacing SHM
            let var_offset = header.var_header_offset as usize;
            let element_size = std::mem::size_of::<irsdk_varHeader>();
            let num = header.num_vars as usize;
            if var_offset.saturating_add(num.saturating_mul(element_size)) > shm_size {
                if !h_event.is_null() {
                    CloseHandle(h_event);
                }
                return Err(crate::error::SimError::InvalidHeader(
                    "var_header_offset out of SHM bounds".into(),
                ));
            }

            let mut vars = HashMap::new();

            for i in 0..num {
                let offset = var_offset + i * element_size;
                let var_header_ptr = shared_mem.add(offset) as *const irsdk_varHeader;
                let var_header = std::ptr::read_unaligned(var_header_ptr);
                let name_str = parse_c_str(&var_header.name);
                vars.insert(name_str, var_header);
            }

            let offsets = crate::iracing::types::IracingOffsets::resolve(&vars);

            Ok(Self {
                shm,
                h_event,
                vars,
                cached_session: std::cell::RefCell::new(None),
                offsets,
            })
        }
    }

    /// Returns `true` when the iRacing sim is actively broadcasting telemetry (status bit 0).
    pub(crate) fn is_connected(&self) -> bool {
        unsafe {
            let offset = std::mem::offset_of!(irsdk_header, status);
            let status = std::ptr::read_unaligned(self.shm.as_ptr().add(offset) as *const i32);
            (status & 1) != 0
        }
    }

    /// Block until the sim signals new data, or until `timeout_ms` elapses.
    ///
    /// Returns `true` when data is (likely) available, `false` on timeout or disconnect.
    /// Falls back to a 16 ms sleep when the event handle is unavailable, then checks
    /// `is_connected()` — callers receive `false` as soon as the sim closes even without
    /// a Win32 event to wake them.
    pub(crate) fn wait_for_data(&self, timeout_ms: u32) -> bool {
        unsafe {
            if self.h_event.is_null() {
                if timeout_ms > 0 {
                    sleep(Duration::from_millis(16));
                }

                self.is_connected()
            } else {
                let wait_result = WaitForSingleObject(self.h_event, timeout_ms);

                wait_result == WAIT_OBJECT_0
            }
        }
    }

    /// Return the session info update version counter.
    /// This counter increments whenever the session info YAML block changes,
    /// so callers can cheaply detect session changes without re-reading the YAML.
    pub fn session_info_update(&self) -> i32 {
        unsafe {
            let shared_mem = self.shm.as_ptr();
            if shared_mem.is_null() {
                return -1;
            }
            let offset = std::mem::offset_of!(irsdk_header, session_info_update);
            std::ptr::read_unaligned(shared_mem.add(offset) as *const i32)
        }
    }

    // Find the double-buffer with the highest tick count and return a pointer to its data.
    fn latest_buffer(&self) -> Option<(*const u8, *const i32, i32)> {
        unsafe {
            let shared_mem = self.shm.as_ptr();

            let header = std::ptr::read_unaligned(shared_mem as *const irsdk_header);

            if header.num_buf <= 0 || header.num_buf as usize > IRSDK_MAX_BUFS {
                return None;
            }

            let mut latest_buf_idx = 0;
            let mut max_tick_count = -1;

            for (i, buf) in header.var_buf[..header.num_buf as usize].iter().enumerate() {
                let tick_count = buf.tick_count;

                if tick_count > max_tick_count {
                    max_tick_count = tick_count;

                    latest_buf_idx = i;
                }
            }

            if max_tick_count < 0 {
                return None;
            }

            let buf_offset = header.var_buf[latest_buf_idx].buf_offset as usize;

            let slot =
                std::ptr::addr_of!((*shared_mem.cast::<irsdk_header>()).var_buf[latest_buf_idx]);
            Some((
                shared_mem.add(buf_offset),
                std::ptr::addr_of!((*slot).tick_count),
                max_tick_count,
            ))
        }
    }

    fn get_latest_data_ptr(&self) -> Option<*const u8> {
        self.latest_buffer().map(|(data, _, _)| data)
    }

    /// Read a single telemetry variable by name from the latest data buffer.
    /// Uses `read_unaligned` because shared-memory offsets are not guaranteed
    /// to satisfy Rust's alignment requirements.
    #[doc(hidden)]
    pub fn read_variable(&self, name: &str) -> Option<TelemetryValue> {
        let var = self.vars.get(name)?;
        let data_ptr = self.get_latest_data_ptr()?;
        unsafe { Self::decode_variable(var, data_ptr) }
    }

    unsafe fn decode_variable(
        var: &irsdk_varHeader,
        data_ptr: *const u8,
    ) -> Option<TelemetryValue> {
        let offset = var.offset as usize;

        unsafe {
            let ptr = data_ptr.add(offset);
            let count = var.count as usize;

            match VarType::from_i32(var.type_)? {
                VarType::Char => {
                    if var.count_as_char != 0 {
                        let slice = std::slice::from_raw_parts(ptr, count);

                        Some(TelemetryValue::String(parse_c_str(slice)))
                    } else if count == 1 {
                        Some(TelemetryValue::Char(std::ptr::read_unaligned(ptr)))
                    } else {
                        let mut vec = Vec::with_capacity(count);

                        for idx in 0..count {
                            vec.push(std::ptr::read_unaligned(ptr.add(idx)));
                        }

                        Some(TelemetryValue::String(crate::decode_cp1252(&vec)))
                    }
                }

                VarType::Bool => {
                    if count == 1 {
                        Some(TelemetryValue::Bool(std::ptr::read_unaligned(ptr) != 0))
                    } else {
                        let mut vec = Vec::with_capacity(count);

                        for idx in 0..count {
                            vec.push(std::ptr::read_unaligned(ptr.add(idx)) != 0);
                        }

                        Some(TelemetryValue::BoolArray(vec))
                    }
                }

                VarType::Int => {
                    let int_ptr = ptr as *const i32;

                    if count == 1 {
                        Some(TelemetryValue::Int(std::ptr::read_unaligned(int_ptr)))
                    } else {
                        let mut vec = Vec::with_capacity(count);

                        for idx in 0..count {
                            vec.push(std::ptr::read_unaligned(int_ptr.add(idx)));
                        }

                        Some(TelemetryValue::IntArray(vec))
                    }
                }

                VarType::BitField => {
                    let uint_ptr = ptr as *const u32;

                    if count == 1 {
                        Some(TelemetryValue::BitField(std::ptr::read_unaligned(uint_ptr)))
                    } else {
                        let mut vec = Vec::with_capacity(count);

                        for idx in 0..count {
                            let u32_val = std::ptr::read_unaligned(uint_ptr.add(idx));

                            vec.push(u32_val as i32);
                        }

                        Some(TelemetryValue::IntArray(vec))
                    }
                }

                VarType::Float => {
                    let float_ptr = ptr as *const f32;

                    if count == 1 {
                        Some(TelemetryValue::Float(std::ptr::read_unaligned(float_ptr)))
                    } else {
                        let mut vec = Vec::with_capacity(count);

                        for idx in 0..count {
                            vec.push(std::ptr::read_unaligned(float_ptr.add(idx)));
                        }

                        Some(TelemetryValue::FloatArray(vec))
                    }
                }

                VarType::Double => {
                    let double_ptr = ptr as *const f64;

                    if count == 1 {
                        Some(TelemetryValue::Double(std::ptr::read_unaligned(double_ptr)))
                    } else {
                        let mut vec = Vec::with_capacity(count);

                        for idx in 0..count {
                            vec.push(std::ptr::read_unaligned(double_ptr.add(idx)));
                        }

                        Some(TelemetryValue::DoubleArray(vec))
                    }
                }
            }
        }
    }

    /// Snapshot every known variable from the latest data buffer into a map.
    pub(crate) fn read_all_variables(&self) -> HashMap<String, TelemetryValue> {
        self.with_stable_buffer(|data| {
            self.vars
                .iter()
                .filter_map(|(name, var)| {
                    let value = unsafe { Self::decode_variable(var, data) }?;
                    Some((name.clone(), value))
                })
                .collect()
        })
        .unwrap_or_default()
    }

    fn with_stable_buffer<T>(&self, read: impl Fn(*const u8) -> T) -> Option<T> {
        for _ in 0..2 {
            let (data, tick_ptr, tick) = self.latest_buffer()?;
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            let result = read(data);
            // The producer can reuse this slot while we decode its variables.
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            if unsafe { tick_ptr.read_volatile() } == tick {
                return Some(result);
            }
        }
        None
    }
    /// Raw YAML session string from iRacing shared memory.
    ///
    /// Since 2027 Season 1, iRacing defaults to UTF-8 and writes
    /// `Encoding: UTF8` in the YAML header. With `irsdkUTF8SessionString=0`
    /// in `app.ini`, the sim substitutes characters outside ISO-8859-1
    /// before writing them to shared memory.
    pub fn session_yaml(&self) -> Option<String> {
        unsafe {
            let shared_mem = self.shm.as_ptr();
            let header = std::ptr::read_unaligned(shared_mem as *const irsdk_header);

            if header.session_info_len <= 0 {
                return None;
            }

            let info_ptr = shared_mem.add(header.session_info_offset as usize);
            let bytes = std::slice::from_raw_parts(info_ptr, header.session_info_len as usize);

            let len = bytes.iter().position(|&x| x == 0).unwrap_or(bytes.len());
            let data = &bytes[..len];

            if session_yaml_is_utf8(data) {
                Some(String::from_utf8_lossy(data).into_owned())
            } else {
                Some(crate::decode_cp1252(data))
            }
        }
    }

    /// All current telemetry variables as a map with sim-native names and units.
    /// Returns an empty map if the selected slot is overwritten on both attempts.
    pub fn telemetry_snapshot(
        &self,
    ) -> std::collections::HashMap<String, crate::types::TelemetryValue> {
        self.read_all_variables()
    }

    /// Metadata for every telemetry variable iRacing currently exposes.
    pub fn var_list_snapshot(&self) -> Vec<crate::types::VarMeta> {
        use crate::iracing::structs::VarType;

        self.vars
            .iter()
            .map(|(name, hdr)| {
                let type_name = match VarType::from_i32(hdr.type_) {
                    Some(VarType::Char) => "char",
                    Some(VarType::Bool) => "bool",
                    Some(VarType::Int) => "int",
                    Some(VarType::BitField) => "bitfield",
                    Some(VarType::Float) => "float",
                    Some(VarType::Double) => "double",
                    None => "unknown",
                };

                let unit = {
                    let len = hdr
                        .unit
                        .iter()
                        .position(|&x| x == 0)
                        .unwrap_or(hdr.unit.len());

                    crate::decode_cp1252(&hdr.unit[..len])
                };

                let desc = {
                    let len = hdr
                        .desc
                        .iter()
                        .position(|&x| x == 0)
                        .unwrap_or(hdr.desc.len());

                    crate::decode_cp1252(&hdr.desc[..len])
                };

                crate::types::VarMeta {
                    name: name.clone(),
                    type_name,
                    unit,
                    desc,
                    count: hdr.count as u32,
                }
            })
            .collect()
    }

    /// Capture a full telemetry frame. Reads all variables from shared memory in one pass.
    pub(crate) fn frame(
        &self,
    ) -> Result<crate::iracing::types::IracingFrame, crate::error::SimError> {
        let data_ptr = self
            .get_latest_data_ptr()
            .ok_or_else(|| crate::error::SimError::InvalidHeader("No valid data buffer".into()))?;
        Ok(crate::iracing::types::IracingFrame::from_raw(
            data_ptr,
            &self.offsets,
        ))
    }

    /// Read the next telemetry frame, blocking up to `timeout_ms`.
    ///
    /// iRacing is **event-driven**: the call blocks on a Win32 data-ready
    /// event and returns as soon as new data arrives (often <1 ms at 60 Hz).
    /// Pass `0` for a non-blocking read.
    ///
    /// - [`ReadResult::Frame`] — new data arrived and was read successfully.
    /// - [`ReadResult::NotReady`] — `timeout_ms` expired without new data
    ///   (sim may be paused or loading).
    /// - [`ReadResult::Disconnected`] — iRacing stopped broadcasting.
    pub fn read_frame(&self, timeout_ms: u32) -> ReadResult<crate::iracing::types::IracingFrame> {
        if !self.wait_for_data(timeout_ms) {
            if !self.is_connected() {
                return ReadResult::Disconnected;
            }

            return ReadResult::NotReady;
        }

        if !self.is_connected() {
            return ReadResult::Disconnected;
        }

        match self.frame() {
            Ok(frame) => ReadResult::Frame(frame),
            Err(_) => ReadResult::NotReady,
        }
    }

    /// Parse the current session-info YAML into an `IracingSession`.
    ///
    /// Automatically caches the parsed representation and only re-parses the large
    /// YAML block if iRacing reports that the session info has changed.
    pub fn session_info(&self) -> Option<crate::iracing::session::IracingSession> {
        let current_version = self.session_info_update();

        if let Some((_, session)) = self
            .cached_session
            .borrow()
            .as_ref()
            .filter(|(v, _)| *v == current_version)
        {
            return Some(session.clone());
        }

        let yaml = self.session_yaml()?;

        let session = crate::iracing::session::IracingSession::from_yaml(&yaml)?;

        *self.cached_session.borrow_mut() = Some((current_version, session.clone()));

        Some(session)
    }
}

/// Closes the data-valid event handle on drop. The shared-memory region is
/// managed by `SharedMemRegion` and cleaned up automatically.
impl Drop for IRsdkConnection {
    fn drop(&mut self) {
        unsafe {
            if !self.h_event.is_null() {
                CloseHandle(self.h_event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iracing::structs::irsdk_header;
    use std::collections::HashMap;
    use std::mem;

    #[test]
    fn utf8_marker_detected_in_the_yaml_header() {
        let yaml = b"---\nWeekendInfo:\n Encoding: UTF8\n TrackName: spa\n";

        assert!(session_yaml_is_utf8(yaml));
    }

    #[test]
    fn missing_utf8_marker_means_iso_8859_1() {
        let yaml = b"---\nWeekendInfo:\n TrackName: spa\n";

        assert!(!session_yaml_is_utf8(yaml));
    }

    #[test]
    fn utf8_marker_is_not_searched_past_the_header() {
        // A driver could put the literal marker in their name; only the header
        // region counts, so a late occurrence must not flip the encoding.
        let mut yaml = b"---\nWeekendInfo:\n TrackName: spa\n".to_vec();
        yaml.resize(UTF8_MARKER_SCAN_LEN, b' ');
        yaml.extend_from_slice(b" UserName: Encoding: UTF8\n");

        assert!(!session_yaml_is_utf8(&yaml));
    }

    #[test]
    fn utf8_detection_handles_yaml_shorter_than_the_scan_window() {
        assert!(!session_yaml_is_utf8(b""));
        assert!(session_yaml_is_utf8(b"Encoding: UTF8"));
    }

    #[test]
    fn session_reads_quoted_utf8_names_and_locale() {
        let yaml = r#"---
WeekendInfo:
 Encoding: UTF8
 Locale: "en-US"
DriverInfo:
 Drivers:
 - UserName: "Иван: #72"
"#;
        let mut buf = make_header(1);
        buf.extend_from_slice(yaml.as_bytes());
        let ptr = buf.as_mut_ptr().cast::<irsdk_header>();
        let mut header = unsafe { ptr.read_unaligned() };
        header.session_info_offset = mem::size_of::<irsdk_header>() as i32;
        header.session_info_len = yaml.len() as i32;
        unsafe { ptr.write_unaligned(header) };
        let conn = unsafe { IRsdkConnection::new_mock(ptr.cast(), HashMap::new()) };
        let session = conn.session_info().unwrap();
        assert_eq!(
            session.get_value("WeekendInfo.Locale").as_deref(),
            Some("en-US")
        );
        assert_eq!(
            session
                .get_value("DriverInfo.Drivers[0].UserName")
                .as_deref(),
            Some("Иван: #72")
        );
    }

    #[test]
    fn car_idx_lap_uses_the_session_count() {
        #[repr(C)]
        struct Mapping {
            header: irsdk_header,
            laps: [i32; 72],
        }
        let mut mapping = Mapping {
            header: unsafe { mem::zeroed() },
            laps: std::array::from_fn(|i| i as i32 + 1),
        };
        mapping.header.num_buf = 1;
        mapping.header.var_buf[0].buf_offset = mem::offset_of!(Mapping, laps) as i32;
        for count in [64, 72] {
            let mut var: irsdk_varHeader = unsafe { mem::zeroed() };
            var.type_ = VarType::Int as i32;
            var.count = count;
            let vars = HashMap::from([("CarIdxLap".into(), var)]);
            let conn =
                unsafe { IRsdkConnection::new_mock(std::ptr::addr_of_mut!(mapping).cast(), vars) };
            assert_eq!(
                conn.frame().unwrap().car_idx_lap,
                mapping.laps[..count as usize]
            );
        }
    }

    fn make_header(status: i32) -> Vec<u8> {
        let mut hdr = unsafe { mem::zeroed::<irsdk_header>() };
        hdr.ver = 2;
        hdr.status = status;
        hdr.num_vars = 0;
        hdr.var_header_offset = mem::size_of::<irsdk_header>() as i32;
        let ptr = &hdr as *const irsdk_header as *const u8;
        unsafe { std::slice::from_raw_parts(ptr, mem::size_of::<irsdk_header>()) }.to_vec()
    }

    #[test]
    fn snapshot_retries_reused_slot_and_discards_repeatedly_overwritten_reads() {
        #[repr(C)]
        struct Mapping {
            header: irsdk_header,
            value: i32,
        }
        let mut mapping = Mapping {
            header: unsafe { mem::zeroed() },
            value: 17,
        };
        mapping.header.num_buf = 1;
        mapping.header.var_buf[0].buf_offset = mem::offset_of!(Mapping, value) as i32;
        let base = std::ptr::addr_of_mut!(mapping);
        let conn = unsafe { IRsdkConnection::new_mock(base.cast(), HashMap::new()) };
        let result = conn.with_stable_buffer(|ptr| unsafe {
            let value = ptr.cast::<i32>().read();
            if value == 17 {
                (*base).value = 42;
                (*base).header.var_buf[0].tick_count += 1;
            }
            value
        });
        assert_eq!(result, Some(42));
        assert_eq!(
            conn.with_stable_buffer(|_| unsafe {
                (*base).header.var_buf[0].tick_count += 1;
            }),
            None
        );
    }

    /// When status bit 0 is set (sim active), `wait_for_data` with no event handle
    /// must sleep ~16 ms and return `true`.
    #[test]
    fn wait_for_data_no_event_connected_returns_true() {
        let mut buf = make_header(1);
        let conn = unsafe { IRsdkConnection::new_mock(buf.as_mut_ptr() as _, HashMap::new()) };
        assert!(conn.wait_for_data(100));
    }

    /// When status bit 0 is clear (sim closed), `wait_for_data` with no event handle
    /// must return `false` — not `true` as the old code did unconditionally.
    #[test]
    fn wait_for_data_no_event_disconnected_returns_false() {
        let mut buf = make_header(0);
        let conn = unsafe { IRsdkConnection::new_mock(buf.as_mut_ptr() as _, HashMap::new()) };
        assert!(!conn.wait_for_data(100));
    }

    /// `is_connected` reflects the status bit independently of the event handle.
    #[test]
    fn is_connected_reads_status_bit() {
        let mut buf_on = make_header(1);
        let conn_on =
            unsafe { IRsdkConnection::new_mock(buf_on.as_mut_ptr() as _, HashMap::new()) };
        assert!(conn_on.is_connected());

        let mut buf_off = make_header(0);
        let conn_off =
            unsafe { IRsdkConnection::new_mock(buf_off.as_mut_ptr() as _, HashMap::new()) };
        assert!(!conn_off.is_connected());
    }
}
