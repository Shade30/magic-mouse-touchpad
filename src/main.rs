//! Shows the Magic Mouse touch surface to the system as a separate touchpad.
//!
//! Reads the touches that the `hid_magicmouse` driver exposes in `/dev/input/eventN`
//! and replays them on a virtual touchpad while enough fingers are on the surface.
//! Scrolling, pinch and other gestures are recognized by libinput and the desktop.
//!
//! While the daemon runs, touch scrolling in the kernel driver is switched off; the
//! previous value is restored on exit. Requires root. Settings are described in
//! `README.md`.

use std::env;
use std::ffi::{c_int, c_long, c_ulong};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const VIRTUAL_SLOTS: usize = 5;
const SOURCE_DRIVER: &str = "magicmouse";
const KERNEL_SCROLL_PARAMETER: &str = "/sys/module/hid_magicmouse/parameters/emulate_scroll_wheel";
const VIRTUAL_NAME: &[u8] = b"Magic Mouse Touch Surface";
const RETRY: Duration = Duration::from_secs(1);
const READ_TIMEOUT_MS: c_int = 1000;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const BTN_TOUCH: u16 = 0x14a;
const FINGER_COUNT_BUTTONS: [u16; VIRTUAL_SLOTS] = [0x145, 0x14d, 0x14e, 0x14f, 0x148];
const INPUT_PROP_POINTER: c_int = 0x00;
const BUS_BLUETOOTH: u16 = 0x05;
const TRACKING_ID_MAX: i32 = 65535;

const O_NONBLOCK: i32 = 0o4000;
const POLLIN: i16 = 0x001;
const SIGINT: c_int = 2;
const SIGTERM: c_int = 15;

const IOC_NONE: c_ulong = 0;
const IOC_WRITE: c_ulong = 1;
const IOC_READ: c_ulong = 2;

const fn ioctl_code(direction: c_ulong, kind: u8, number: c_ulong, size: usize) -> c_ulong {
    (direction << 30) | ((size as c_ulong) << 16) | ((kind as c_ulong) << 8) | number
}

const UI_DEV_CREATE: c_ulong = ioctl_code(IOC_NONE, b'U', 1, 0);
const UI_DEV_DESTROY: c_ulong = ioctl_code(IOC_NONE, b'U', 2, 0);
const UI_DEV_SETUP: c_ulong = ioctl_code(IOC_WRITE, b'U', 3, size_of::<UinputSetup>());
const UI_ABS_SETUP: c_ulong = ioctl_code(IOC_WRITE, b'U', 4, size_of::<UinputAbsSetup>());
const UI_SET_EVBIT: c_ulong = ioctl_code(IOC_WRITE, b'U', 100, size_of::<c_int>());
const UI_SET_KEYBIT: c_ulong = ioctl_code(IOC_WRITE, b'U', 101, size_of::<c_int>());
const UI_SET_ABSBIT: c_ulong = ioctl_code(IOC_WRITE, b'U', 103, size_of::<c_int>());
const UI_SET_PROPBIT: c_ulong = ioctl_code(IOC_WRITE, b'U', 110, size_of::<c_int>());

const INPUT_EVENT_SIZE: usize = 2 * size_of::<c_long>() + 8;

#[repr(C)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

#[repr(C)]
struct UinputSetup {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    info: AbsInfo,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, timeout_ms: c_int) -> c_int;
    fn signal(number: c_int, handler: extern "C" fn(c_int)) -> usize;
}

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn request_stop(_signal: c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::SeqCst)
}

fn ioctl_with_value(file: &File, request: c_ulong, value: c_int) -> io::Result<()> {
    // SAFETY: the UI_SET_* and UI_DEV_* requests take an integer by value.
    let result = unsafe { ioctl(file.as_raw_fd(), request, value) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn ioctl_with_pointer<T>(file: &File, request: c_ulong, data: *mut T) -> io::Result<()> {
    // SAFETY: the caller passes a buffer of the size encoded in the request.
    let result = unsafe { ioctl(file.as_raw_fd(), request, data) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Setting values taken from the `MAGIC_MOUSE_*` environment variables.
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    min_fingers: usize,
    max_fingers: usize,
    start_movement_mm: f64,
    surface_width_mm: f64,
    surface_height_mm: f64,
    disable_kernel_scroll: bool,
}

impl Settings {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Settings, String> {
        fn parse<T: std::str::FromStr>(
            lookup: &impl Fn(&str) -> Option<String>,
            name: &str,
            default: T,
        ) -> Result<T, String> {
            match lookup(name).filter(|raw| !raw.trim().is_empty()) {
                None => Ok(default),
                Some(raw) => raw
                    .trim()
                    .parse()
                    .map_err(|_| format!("Invalid value {name}={raw}")),
            }
        }

        let settings = Settings {
            min_fingers: parse(&lookup, "MAGIC_MOUSE_MIN_FINGERS", 2)?,
            max_fingers: parse(&lookup, "MAGIC_MOUSE_MAX_FINGERS", VIRTUAL_SLOTS)?,
            start_movement_mm: parse(&lookup, "MAGIC_MOUSE_START_MOVEMENT_MM", 2.0)?,
            surface_width_mm: parse(&lookup, "MAGIC_MOUSE_SURFACE_WIDTH_MM", 51.52)?,
            surface_height_mm: parse(&lookup, "MAGIC_MOUSE_SURFACE_HEIGHT_MM", 90.56)?,
            disable_kernel_scroll: parse(&lookup, "MAGIC_MOUSE_DISABLE_KERNEL_SCROLL", 1u8)? != 0,
        };
        let fingers_valid = 1 <= settings.min_fingers
            && settings.min_fingers <= settings.max_fingers
            && settings.max_fingers <= VIRTUAL_SLOTS;
        if !fingers_valid {
            return Err(format!(
                "Expected 1 <= MAGIC_MOUSE_MIN_FINGERS <= MAGIC_MOUSE_MAX_FINGERS <= {VIRTUAL_SLOTS}"
            ));
        }
        let sizes_valid = settings.start_movement_mm >= 0.0
            && settings.surface_width_mm > 0.0
            && settings.surface_height_mm > 0.0;
        if !sizes_valid {
            return Err(
                "Surface dimensions must be positive and the movement threshold non-negative"
                    .into(),
            );
        }
        Ok(settings)
    }

    fn forwards(&self, finger_count: usize) -> bool {
        (self.min_fingers..=self.max_fingers).contains(&finger_count)
    }
}

/// Value range of one device axis.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AxisRange {
    minimum: i32,
    maximum: i32,
}

impl AxisRange {
    fn units_per_mm(self, size_mm: f64) -> i32 {
        (f64::from(self.maximum - self.minimum) / size_mm)
            .round()
            .max(1.0) as i32
    }

    fn clamp(self, value: i32) -> i32 {
        value.clamp(self.minimum, self.maximum)
    }
}

/// One touch: the driver's slot and tracking id plus coordinates in device units.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Contact {
    slot: usize,
    tracking_id: i32,
    x: i32,
    y: i32,
}

impl Contact {
    fn same_touch(&self, other: &Contact) -> bool {
        self.slot == other.slot && self.tracking_id == other.tracking_id
    }
}

fn find_source_path() -> Option<String> {
    for entry in fs::read_dir("/sys/class/input").ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("event") {
            continue;
        }
        let device = entry.path().join("device");
        let driver = fs::canonicalize(device.join("device/driver")).ok();
        let driver_matches = driver
            .as_deref()
            .and_then(Path::file_name)
            .is_some_and(|driver_name| driver_name == SOURCE_DRIVER);
        let has_slots = fs::read_to_string(device.join("capabilities/abs"))
            .ok()
            .and_then(|text| u64::from_str_radix(text.split_whitespace().last()?, 16).ok())
            .is_some_and(|lowest_word| (lowest_word >> ABS_MT_SLOT) & 1 == 1);
        if driver_matches && has_slots {
            return Some(format!("/dev/input/{name}"));
        }
    }
    None
}

#[derive(Clone, Copy)]
struct SourceSlot {
    tracking_id: i32,
    x: i32,
    y: i32,
}

/// Touches of the physical mouse exactly as the kernel driver reports them.
struct TouchSource {
    path: String,
    file: File,
    x_range: AxisRange,
    y_range: AxisRange,
    slots: Vec<SourceSlot>,
    current_slot: usize,
    resync_needed: bool,
}

impl TouchSource {
    fn open(path: String) -> io::Result<TouchSource> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(&path)?;
        let x_range = Self::axis_range(&file, ABS_MT_POSITION_X)?;
        let y_range = Self::axis_range(&file, ABS_MT_POSITION_Y)?;
        let slot_count = (Self::axis_range(&file, ABS_MT_SLOT)?.maximum + 1).max(1) as usize;
        let mut source = TouchSource {
            path,
            file,
            x_range,
            y_range,
            slots: vec![
                SourceSlot {
                    tracking_id: -1,
                    x: 0,
                    y: 0
                };
                slot_count
            ],
            current_slot: 0,
            resync_needed: false,
        };
        source.load_slots()?;
        Ok(source)
    }

    fn axis_range(file: &File, code: u16) -> io::Result<AxisRange> {
        let mut info = AbsInfo {
            value: 0,
            minimum: 0,
            maximum: 0,
            fuzz: 0,
            flat: 0,
            resolution: 0,
        };
        let request = ioctl_code(
            IOC_READ,
            b'E',
            0x40 + c_ulong::from(code),
            size_of::<AbsInfo>(),
        );
        ioctl_with_pointer(file, request, &mut info)?;
        Ok(AxisRange {
            minimum: info.minimum,
            maximum: info.maximum,
        })
    }

    fn slot_values(&self, code: u16) -> io::Result<Vec<i32>> {
        let mut buffer = vec![0i32; self.slots.len() + 1];
        buffer[0] = i32::from(code);
        let request = ioctl_code(IOC_READ, b'E', 0x0a, buffer.len() * size_of::<i32>());
        ioctl_with_pointer(&self.file, request, buffer.as_mut_ptr())?;
        Ok(buffer.split_off(1))
    }

    fn load_slots(&mut self) -> io::Result<()> {
        let tracking_ids = self.slot_values(ABS_MT_TRACKING_ID)?;
        let xs = self.slot_values(ABS_MT_POSITION_X)?;
        let ys = self.slot_values(ABS_MT_POSITION_Y)?;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            *slot = SourceSlot {
                tracking_id: tracking_ids[index],
                x: xs[index],
                y: ys[index],
            };
        }
        self.resync_needed = false;
        Ok(())
    }

    fn contacts(&self) -> Vec<Contact> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.tracking_id >= 0)
            .map(|(index, slot)| Contact {
                slot: index,
                tracking_id: slot.tracking_id,
                x: slot.x,
                y: slot.y,
            })
            .collect()
    }

    /// Waits for events for at most a second and returns the touches of every
    /// completed frame. Returns an error once the device has disconnected.
    fn read_frames(&mut self) -> io::Result<Vec<Vec<Contact>>> {
        let mut poll_fd = PollFd {
            fd: self.file.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: the pointer refers to one properly initialized structure.
        let ready = unsafe { poll(&mut poll_fd, 1, READ_TIMEOUT_MS) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(Vec::new())
            } else {
                Err(error)
            };
        }
        if ready == 0 {
            return Ok(Vec::new());
        }
        let mut data = [0u8; INPUT_EVENT_SIZE * 256];
        let length = match self.file.read(&mut data) {
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut frames = Vec::new();
        for event in data[..length].as_chunks::<INPUT_EVENT_SIZE>().0 {
            let fields = &event[INPUT_EVENT_SIZE - 8..];
            let kind = u16::from_ne_bytes([fields[0], fields[1]]);
            let code = u16::from_ne_bytes([fields[2], fields[3]]);
            let value = i32::from_ne_bytes([fields[4], fields[5], fields[6], fields[7]]);
            match (kind, code) {
                (EV_ABS, ABS_MT_SLOT) => {
                    if (0..self.slots.len() as i32).contains(&value) {
                        self.current_slot = value as usize;
                    }
                }
                (EV_ABS, ABS_MT_TRACKING_ID) => self.slots[self.current_slot].tracking_id = value,
                (EV_ABS, ABS_MT_POSITION_X) => self.slots[self.current_slot].x = value,
                (EV_ABS, ABS_MT_POSITION_Y) => self.slots[self.current_slot].y = value,
                (EV_SYN, SYN_DROPPED) => self.resync_needed = true,
                (EV_SYN, SYN_REPORT) => {
                    if self.resync_needed {
                        self.load_slots()?;
                    }
                    frames.push(self.contacts());
                }
                _ => {}
            }
        }
        Ok(frames)
    }
}

/// Hides fingers that rest motionless on the mouse from the touchpad.
///
/// Touches pass through only once at least one finger has moved clearly beyond the
/// threshold libinput uses to tell motion from a tap. Fingers that merely rest on
/// the mouse or touch it briefly therefore never produce accidental clicks.
struct MovementGate {
    units_per_mm_x: f64,
    units_per_mm_y: f64,
    threshold_mm: f64,
    start_positions: Vec<Contact>,
    open: bool,
}

impl MovementGate {
    fn new(units_per_mm_x: i32, units_per_mm_y: i32, threshold_mm: f64) -> MovementGate {
        MovementGate {
            units_per_mm_x: f64::from(units_per_mm_x),
            units_per_mm_y: f64::from(units_per_mm_y),
            threshold_mm,
            start_positions: Vec::new(),
            open: false,
        }
    }

    fn moved_far_enough(&self, contacts: &[Contact]) -> bool {
        contacts
            .iter()
            .zip(&self.start_positions)
            .any(|(contact, start)| {
                let distance_x_mm = f64::from(contact.x - start.x) / self.units_per_mm_x;
                let distance_y_mm = f64::from(contact.y - start.y) / self.units_per_mm_y;
                distance_x_mm.hypot(distance_y_mm) >= self.threshold_mm
            })
    }

    /// Returns the frames to hand to the touchpad in place of the next mouse frame.
    fn frames(&mut self, contacts: Vec<Contact>) -> Vec<Vec<Contact>> {
        if contacts.is_empty() {
            self.start_positions.clear();
            self.open = false;
            return vec![Vec::new()];
        }
        if self.open {
            return vec![contacts];
        }
        self.start_positions = contacts
            .iter()
            .map(|contact| {
                let known_start = self
                    .start_positions
                    .iter()
                    .find(|start| start.same_touch(contact));
                *known_start.unwrap_or(contact)
            })
            .collect();
        if !self.moved_far_enough(&contacts) {
            return Vec::new();
        }
        self.open = true;
        vec![self.start_positions.clone(), contacts]
    }
}

/// Touchpad event stream in the multitouch type B protocol that mirrors given touches.
struct VirtualTouchpad<W: Write> {
    output: W,
    x_range: AxisRange,
    y_range: AxisRange,
    assigned: [Option<Contact>; VIRTUAL_SLOTS],
    next_tracking_id: i32,
    pending: Vec<u8>,
}

impl<W: Write> VirtualTouchpad<W> {
    fn new(output: W, x_range: AxisRange, y_range: AxisRange) -> VirtualTouchpad<W> {
        VirtualTouchpad {
            output,
            x_range,
            y_range,
            assigned: [None; VIRTUAL_SLOTS],
            next_tracking_id: 1,
            pending: Vec::new(),
        }
    }

    fn emit(&mut self, kind: u16, code: u16, value: i32) {
        self.pending.extend_from_slice(&[0u8; INPUT_EVENT_SIZE - 8]);
        self.pending.extend_from_slice(&kind.to_ne_bytes());
        self.pending.extend_from_slice(&code.to_ne_bytes());
        self.pending.extend_from_slice(&value.to_ne_bytes());
    }

    fn finish_frame(&mut self) -> io::Result<()> {
        let count = self.assigned.iter().flatten().count();
        self.emit(EV_KEY, BTN_TOUCH, i32::from(count > 0));
        for (index, button) in FINGER_COUNT_BUTTONS.into_iter().enumerate() {
            self.emit(EV_KEY, button, i32::from(index + 1 == count));
        }
        self.emit(EV_SYN, SYN_REPORT, 0);
        let result = self.output.write_all(&self.pending);
        self.pending.clear();
        result
    }

    fn slot_of(&self, contact: &Contact) -> Option<usize> {
        self.assigned
            .iter()
            .position(|assigned| assigned.is_some_and(|known| known.same_touch(contact)))
    }

    fn allocate_tracking_id(&mut self) -> i32 {
        let tracking_id = self.next_tracking_id;
        self.next_tracking_id = tracking_id % TRACKING_ID_MAX + 1;
        tracking_id
    }

    /// Makes the virtual touches match the given ones. There are never more touches
    /// than slots: the settings cap their number.
    fn write_frame(&mut self, contacts: &[Contact]) -> io::Result<()> {
        if contacts.is_empty() && self.assigned.iter().all(Option::is_none) {
            return Ok(());
        }

        let mut lifted_any = false;
        for slot in 0..VIRTUAL_SLOTS {
            let still_down = self.assigned[slot]
                .is_some_and(|known| contacts.iter().any(|contact| contact.same_touch(&known)));
            if self.assigned[slot].is_some() && !still_down {
                self.assigned[slot] = None;
                self.emit(EV_ABS, ABS_MT_SLOT, slot as i32);
                self.emit(EV_ABS, ABS_MT_TRACKING_ID, -1);
                lifted_any = true;
            }
        }
        let has_new_contacts = contacts
            .iter()
            .any(|contact| self.slot_of(contact).is_none());
        if lifted_any && has_new_contacts {
            self.finish_frame()?;
        }

        for contact in contacts {
            let known_slot = self.slot_of(contact);
            let free_slot = self.assigned.iter().position(Option::is_none);
            let Some(slot) = known_slot.or(free_slot) else {
                continue;
            };
            self.assigned[slot] = Some(*contact);
            self.emit(EV_ABS, ABS_MT_SLOT, slot as i32);
            if known_slot.is_none() {
                let tracking_id = self.allocate_tracking_id();
                self.emit(EV_ABS, ABS_MT_TRACKING_ID, tracking_id);
            }
            self.emit(EV_ABS, ABS_MT_POSITION_X, self.x_range.clamp(contact.x));
            self.emit(EV_ABS, ABS_MT_POSITION_Y, self.y_range.clamp(contact.y));
        }

        if let Some(first) = contacts.first() {
            self.emit(EV_ABS, ABS_X, self.x_range.clamp(first.x));
            self.emit(EV_ABS, ABS_Y, self.y_range.clamp(first.y));
        }
        self.finish_frame()
    }

    fn release_all(&mut self) -> io::Result<()> {
        self.write_frame(&[])
    }
}

/// A uinput device that exists for as long as this value is alive.
struct UinputDevice {
    file: File,
}

impl UinputDevice {
    fn create(
        x_range: AxisRange,
        y_range: AxisRange,
        settings: &Settings,
    ) -> io::Result<UinputDevice> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open("/dev/uinput")?;
        for kind in [EV_KEY, EV_ABS] {
            ioctl_with_value(&file, UI_SET_EVBIT, c_int::from(kind))?;
        }
        for key in FINGER_COUNT_BUTTONS.into_iter().chain([BTN_TOUCH]) {
            ioctl_with_value(&file, UI_SET_KEYBIT, c_int::from(key))?;
        }
        ioctl_with_value(&file, UI_SET_PROPBIT, INPUT_PROP_POINTER)?;

        let x_axis = (x_range, x_range.units_per_mm(settings.surface_width_mm));
        let y_axis = (y_range, y_range.units_per_mm(settings.surface_height_mm));
        let slot_axis = (
            AxisRange {
                minimum: 0,
                maximum: VIRTUAL_SLOTS as i32 - 1,
            },
            0,
        );
        let tracking_axis = (
            AxisRange {
                minimum: 0,
                maximum: TRACKING_ID_MAX,
            },
            0,
        );
        let axes = [
            (ABS_X, x_axis),
            (ABS_Y, y_axis),
            (ABS_MT_SLOT, slot_axis),
            (ABS_MT_POSITION_X, x_axis),
            (ABS_MT_POSITION_Y, y_axis),
            (ABS_MT_TRACKING_ID, tracking_axis),
        ];
        for (code, (range, resolution)) in axes {
            ioctl_with_value(&file, UI_SET_ABSBIT, c_int::from(code))?;
            let mut setup = UinputAbsSetup {
                code,
                info: AbsInfo {
                    value: 0,
                    minimum: range.minimum,
                    maximum: range.maximum,
                    fuzz: 0,
                    flat: 0,
                    resolution,
                },
            };
            ioctl_with_pointer(&file, UI_ABS_SETUP, &mut setup)?;
        }

        let mut name = [0u8; 80];
        name[..VIRTUAL_NAME.len()].copy_from_slice(VIRTUAL_NAME);
        // The Bluetooth bus marks the touchpad as external, so libinput applies neither
        // disable-while-typing nor edge palm zones to it.
        let mut setup = UinputSetup {
            bustype: BUS_BLUETOOTH,
            vendor: 0x0001,
            product: 0x0001,
            version: 1,
            name,
            ff_effects_max: 0,
        };
        ioctl_with_pointer(&file, UI_DEV_SETUP, &mut setup)?;
        ioctl_with_value(&file, UI_DEV_CREATE, 0)?;
        Ok(UinputDevice { file })
    }
}

impl Write for UinputDevice {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.file.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        let _ = ioctl_with_value(&self.file, UI_DEV_DESTROY, 0);
    }
}

/// Touch scrolling in the kernel driver, which the daemon switches off while it runs.
struct KernelScroll {
    original: Option<String>,
}

impl KernelScroll {
    fn disable(&mut self) {
        let result = fs::read_to_string(KERNEL_SCROLL_PARAMETER).and_then(|text| {
            let current = text.trim().to_string();
            if current != "N" {
                fs::write(KERNEL_SCROLL_PARAMETER, "0\n")?;
                println!("Kernel driver scrolling disabled");
            }
            self.original.get_or_insert(current);
            Ok(())
        });
        if let Err(error) = result {
            println!("Could not disable kernel driver scrolling: {error}");
        }
    }

    fn restore(&self) {
        if self.original.as_deref() != Some("Y") {
            return;
        }
        match fs::write(KERNEL_SCROLL_PARAMETER, "1\n") {
            Ok(()) => println!("Kernel driver scrolling restored"),
            Err(error) => println!("Could not restore kernel driver scrolling: {error}"),
        }
    }
}

fn forward_until_disconnect(
    mut source: TouchSource,
    touchpad: &mut VirtualTouchpad<UinputDevice>,
    settings: &Settings,
) -> io::Result<()> {
    println!("Reading touches from {}", source.path);
    let mut gate = MovementGate::new(
        source.x_range.units_per_mm(settings.surface_width_mm),
        source.y_range.units_per_mm(settings.surface_height_mm),
        settings.start_movement_mm,
    );
    while !stop_requested() {
        let frames = match source.read_frames() {
            Ok(frames) => frames,
            Err(error) => {
                println!("Mouse disconnected ({error}), waiting for it to reconnect");
                break;
            }
        };
        for contacts in frames {
            let forwarded = if settings.forwards(contacts.len()) {
                contacts
            } else {
                Vec::new()
            };
            for frame in gate.frames(forwarded) {
                touchpad.write_frame(&frame)?;
            }
        }
    }
    touchpad.release_all()
}

fn run(settings: &Settings, kernel_scroll: &mut KernelScroll) -> io::Result<()> {
    let mut touchpad: Option<VirtualTouchpad<UinputDevice>> = None;
    let mut waiting_logged = false;
    while !stop_requested() {
        let source = match find_source_path().map(TouchSource::open) {
            Some(Ok(source)) => source,
            Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {
                if !waiting_logged {
                    println!("Magic Mouse not found, waiting for it to connect");
                    waiting_logged = true;
                }
                thread::sleep(RETRY);
                continue;
            }
        };
        waiting_logged = false;
        if settings.disable_kernel_scroll {
            kernel_scroll.disable();
        }
        if touchpad.is_none() {
            let device = UinputDevice::create(source.x_range, source.y_range, settings)?;
            touchpad = Some(VirtualTouchpad::new(device, source.x_range, source.y_range));
            println!("Virtual touchpad created");
        }
        if let Some(touchpad) = touchpad.as_mut() {
            forward_until_disconnect(source, touchpad, settings)?;
        }
        if !stop_requested() {
            thread::sleep(RETRY);
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let settings = match Settings::from_lookup(|name| env::var(name).ok()) {
        Ok(settings) => settings,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    // SAFETY: the handler only sets an atomic flag.
    unsafe {
        signal(SIGTERM, request_stop);
        signal(SIGINT, request_stop);
    }
    let mut kernel_scroll = KernelScroll { original: None };
    let result = run(&settings, &mut kernel_scroll);
    kernel_scroll.restore();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const X_RANGE: AxisRange = AxisRange {
        minimum: -1100,
        maximum: 1258,
    };
    const Y_RANGE: AxisRange = AxisRange {
        minimum: -1589,
        maximum: 2047,
    };

    fn contact(slot: usize, x: i32, y: i32) -> Contact {
        Contact {
            slot,
            tracking_id: 100 + slot as i32,
            x,
            y,
        }
    }

    fn decode(bytes: &[u8]) -> Vec<(u16, u16, i32)> {
        bytes
            .as_chunks::<INPUT_EVENT_SIZE>()
            .0
            .iter()
            .map(|event| {
                let fields = &event[INPUT_EVENT_SIZE - 8..];
                (
                    u16::from_ne_bytes([fields[0], fields[1]]),
                    u16::from_ne_bytes([fields[2], fields[3]]),
                    i32::from_ne_bytes([fields[4], fields[5], fields[6], fields[7]]),
                )
            })
            .collect()
    }

    fn settings_from(pairs: &[(&str, &str)]) -> Result<Settings, String> {
        Settings::from_lookup(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn ioctl_codes_match_kernel_headers() {
        assert_eq!(UI_DEV_CREATE, 0x5501);
        assert_eq!(UI_DEV_DESTROY, 0x5502);
        assert_eq!(UI_DEV_SETUP, 0x405c_5503);
        assert_eq!(UI_ABS_SETUP, 0x401c_5504);
        assert_eq!(UI_SET_EVBIT, 0x4004_5564);
        assert_eq!(UI_SET_KEYBIT, 0x4004_5565);
        assert_eq!(UI_SET_ABSBIT, 0x4004_5567);
        assert_eq!(UI_SET_PROPBIT, 0x4004_556e);
        assert_eq!(
            ioctl_code(IOC_READ, b'E', 0x40 + 0x35, size_of::<AbsInfo>()),
            0x8018_4575
        );
        assert_eq!(INPUT_EVENT_SIZE, 24);
    }

    #[test]
    fn settings_default_to_two_finger_gestures() {
        let settings = settings_from(&[]).unwrap();

        assert_eq!((settings.min_fingers, settings.max_fingers), (2, 5));
        assert!(settings.disable_kernel_scroll);
        assert!(!settings.forwards(1));
        assert!(settings.forwards(2));
        assert!(!settings.forwards(6));
    }

    #[test]
    fn settings_reject_invalid_values() {
        assert!(settings_from(&[("MAGIC_MOUSE_MIN_FINGERS", "two")]).is_err());
        assert!(settings_from(&[
            ("MAGIC_MOUSE_MIN_FINGERS", "4"),
            ("MAGIC_MOUSE_MAX_FINGERS", "3")
        ])
        .is_err());
        assert!(settings_from(&[("MAGIC_MOUSE_MAX_FINGERS", "6")]).is_err());
        assert!(settings_from(&[("MAGIC_MOUSE_SURFACE_WIDTH_MM", "0")]).is_err());
    }

    #[test]
    fn settings_read_overrides() {
        let settings = settings_from(&[
            ("MAGIC_MOUSE_MAX_FINGERS", "2"),
            ("MAGIC_MOUSE_START_MOVEMENT_MM", "3.5"),
            ("MAGIC_MOUSE_DISABLE_KERNEL_SCROLL", "0"),
        ])
        .unwrap();

        assert_eq!(settings.max_fingers, 2);
        assert_eq!(settings.start_movement_mm, 3.5);
        assert!(!settings.disable_kernel_scroll);
    }

    #[test]
    fn surface_resolution_follows_physical_size() {
        assert_eq!(X_RANGE.units_per_mm(51.52), 46);
        assert_eq!(Y_RANGE.units_per_mm(90.56), 40);
    }

    #[test]
    fn gate_hides_resting_fingers_and_replays_the_start() {
        let mut gate = MovementGate::new(46, 40, 2.0);
        let resting = vec![contact(0, 0, 0), contact(1, 500, 0)];
        let jitter = vec![contact(0, 30, 20), contact(1, 500, 10)];
        let moved = vec![contact(0, 0, 90), contact(1, 500, 10)];

        assert!(gate.frames(resting.clone()).is_empty());
        assert!(gate.frames(jitter).is_empty());
        assert_eq!(
            gate.frames(moved.clone()),
            vec![resting.clone(), moved.clone()]
        );
        assert_eq!(gate.frames(moved.clone()), vec![moved]);
        assert_eq!(gate.frames(Vec::new()), vec![Vec::new()]);
        assert!(gate.frames(resting).is_empty());
    }

    #[test]
    fn touchpad_reports_two_contacts_then_releases_them() {
        let mut touchpad = VirtualTouchpad::new(Vec::new(), X_RANGE, Y_RANGE);

        touchpad
            .write_frame(&[contact(3, -200, 400), contact(9, 5000, -100)])
            .unwrap();
        let down = decode(&touchpad.output);
        touchpad.output.clear();
        touchpad.release_all().unwrap();
        let up = decode(&touchpad.output);

        assert_eq!(
            down,
            vec![
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, 1),
                (EV_ABS, ABS_MT_POSITION_X, -200),
                (EV_ABS, ABS_MT_POSITION_Y, 400),
                (EV_ABS, ABS_MT_SLOT, 1),
                (EV_ABS, ABS_MT_TRACKING_ID, 2),
                (EV_ABS, ABS_MT_POSITION_X, 1258),
                (EV_ABS, ABS_MT_POSITION_Y, -100),
                (EV_ABS, ABS_X, -200),
                (EV_ABS, ABS_Y, 400),
                (EV_KEY, BTN_TOUCH, 1),
                (EV_KEY, 0x145, 0),
                (EV_KEY, 0x14d, 1),
                (EV_KEY, 0x14e, 0),
                (EV_KEY, 0x14f, 0),
                (EV_KEY, 0x148, 0),
                (EV_SYN, SYN_REPORT, 0),
            ]
        );
        assert_eq!(
            &up[..5],
            &[
                (EV_ABS, ABS_MT_SLOT, 0),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_ABS, ABS_MT_SLOT, 1),
                (EV_ABS, ABS_MT_TRACKING_ID, -1),
                (EV_KEY, BTN_TOUCH, 0),
            ]
        );
        assert_eq!(up.last(), Some(&(EV_SYN, SYN_REPORT, 0)));
    }

    #[test]
    fn touchpad_separates_a_lift_from_a_new_touch_in_the_same_slot() {
        let mut touchpad = VirtualTouchpad::new(Vec::new(), X_RANGE, Y_RANGE);
        touchpad
            .write_frame(&[contact(0, 0, 0), contact(1, 100, 0)])
            .unwrap();
        touchpad.output.clear();

        let replaced = Contact {
            tracking_id: 777,
            ..contact(1, 120, 0)
        };
        touchpad.write_frame(&[contact(0, 0, 0), replaced]).unwrap();
        let events = decode(&touchpad.output);

        let reports = events
            .iter()
            .filter(|event| **event == (EV_SYN, SYN_REPORT, 0))
            .count();
        assert_eq!(reports, 2);
        assert_eq!(
            &events[..2],
            &[(EV_ABS, ABS_MT_SLOT, 1), (EV_ABS, ABS_MT_TRACKING_ID, -1)]
        );
        assert!(events.contains(&(EV_ABS, ABS_MT_TRACKING_ID, 3)));
    }

    /// Creates a real device; run it manually with `cargo test -- --ignored`.
    #[test]
    #[ignore = "needs write access to /dev/uinput"]
    fn uinput_device_appears_in_the_system() {
        let settings = settings_from(&[]).unwrap();
        let _device = UinputDevice::create(X_RANGE, Y_RANGE, &settings).unwrap();
        thread::sleep(Duration::from_secs(2));

        let name = String::from_utf8_lossy(VIRTUAL_NAME).into_owned();
        let found = fs::read_dir("/sys/class/input")
            .unwrap()
            .flatten()
            .any(|entry| {
                fs::read_to_string(entry.path().join("device/name"))
                    .is_ok_and(|text| text.trim() == name)
            });
        assert!(found);
    }

    #[test]
    fn touchpad_stays_silent_without_contacts() {
        let mut touchpad = VirtualTouchpad::new(Vec::new(), X_RANGE, Y_RANGE);

        touchpad.write_frame(&[]).unwrap();

        assert!(touchpad.output.is_empty());
    }
}
