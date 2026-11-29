use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::mem;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::errors::{Error, ErrorKind, Result};
use super::event::InputEvent;
use super::constants::{
    EVIOCGID,
    UI_SET_EVBIT,
    UI_SET_KEYBIT,
    UI_SET_RELBIT,
    UI_SET_ABSBIT,
    UI_SET_MSCBIT,
    UI_SET_LEDBIT,
    UI_SET_SNDBIT,
    UI_SET_FFBIT,
    UI_SET_PHYS,
    UI_SET_SWBIT,
    UI_SET_PROPBIT,
    UI_ABS_SETUP,
    UI_DEV_SETUP,
    UI_DEV_CREATE,
    EV_SYN,
    EV_KEY,
    EV_REL,
    EV_ABS,
    EV_MSC,
    EV_SW,
    EV_LED,
    EV_SND,
    EV_FF,
    EV_MAX,
    KEY_MAX,
    REL_MAX,
    ABS_MAX,
    MSC_MAX,
    SW_MAX,
    LED_MAX,
    SND_MAX,
    FF_MAX,
    INPUT_PROP_MAX,
    REL_WHEEL,
    REL_HWHEEL,
    REL_WHEEL_HI_RES,
    REL_HWHEEL_HI_RES,
    SYN_REPORT,
    BTN_TOOL_FIRST,
    BTN_TOOL_LAST,
    BTN_TOUCH,
    BTN_STYLUS_KEYS,
    ABS_MT_SLOT,
    ABS_MT_FIRST,
    ABS_MT_TRACKING_ID,
    ABS_MT_POSITION_X,
    ABS_MT_POSITION_Y,
    ABS_MT_LAST,
    SCROLL_DEVICE_NAME,
    SCROLL_DEVICE_ID,
};

// Upper bound on touch slots accepted from a device
const MAX_SLOTS: usize = 64;
// Attempts, 10ms apart, to find the event node of a new uinput device
const EVENT_PATH_ATTEMPTS: usize = 100;

#[repr(C)]
struct UinputAbsSetup {
    code: u16,
    _padding: u16,
    absinfo: AbsInfo,
}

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
    id: [u16; 4],
    name: [u8; 80],
    ff_effects_max: u32,
}

fn bit_is_set(bits: &[u8], bit: usize) -> bool {
    let byte_idx = bit / 8;
    let bit_idx = bit % 8;
    byte_idx < bits.len() && (bits[byte_idx] & (1 << bit_idx)) != 0
}

const fn eviocgbit(ev: u32, len: u32) -> libc::c_ulong {
    (2u64 << 30) | (((len as u64) & 0x3fff) << 16) | (0x45u64 << 8) | (0x20 + ev) as u64
}

const fn eviocgabs(abs: u32) -> libc::c_ulong {
    (2u64 << 30) | (24u64 << 16) | (0x45u64 << 8) | (0x40 + abs) as u64
}

const fn ioc_read(kind: u8, nr: u32, len: u32) -> libc::c_ulong {
    (2u64 << 30) | (((len as u64) & 0x3fff) << 16) | ((kind as u64) << 8) | nr as u64
}

fn open_uinput() -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .map_err(|e| {
            Error::wrap(e, ErrorKind::Read)
                .with_msg("scroll: Failed to open uinput device")
        })
}

fn copy_capabilities(source_fd: RawFd, ufd: RawFd, force_feedback: bool) -> Result<()> {
    unsafe {
        let mut ev_bits = [0u8; (EV_MAX + 7) / 8 + 1];
        if libc::ioctl(
            source_fd,
            eviocgbit(0, ev_bits.len() as u32),
            ev_bits.as_mut_ptr(),
        ) < 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to get event types from source device"));
        }

        if bit_is_set(&ev_bits, EV_KEY as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_KEY);
            let mut key_bits = [0u8; (KEY_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_KEY as u32, key_bits.len() as u32),
                key_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=KEY_MAX {
                    if bit_is_set(&key_bits, code) {
                        libc::ioctl(ufd, UI_SET_KEYBIT, code as libc::c_int);
                    }
                }
            }
        }

        if bit_is_set(&ev_bits, EV_REL as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_REL);
            let mut rel_bits = [0u8; (REL_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_REL as u32, rel_bits.len() as u32),
                rel_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=REL_MAX {
                    if bit_is_set(&rel_bits, code) {
                        libc::ioctl(ufd, UI_SET_RELBIT, code as libc::c_int);
                    }
                }
            }
        }

        if bit_is_set(&ev_bits, EV_ABS as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_ABS);
            let mut abs_bits = [0u8; (ABS_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_ABS as u32, abs_bits.len() as u32),
                abs_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=ABS_MAX {
                    if bit_is_set(&abs_bits, code) {
                        libc::ioctl(ufd, UI_SET_ABSBIT, code as libc::c_int);

                        let mut absinfo: AbsInfo = mem::zeroed();
                        if libc::ioctl(source_fd, eviocgabs(code as u32), &mut absinfo) >= 0 {
                            let abs_setup = UinputAbsSetup {
                                code: code as u16,
                                _padding: 0,
                                absinfo,
                            };
                            libc::ioctl(ufd, UI_ABS_SETUP, &abs_setup);
                        }
                    }
                }
            }
        }

        if bit_is_set(&ev_bits, EV_MSC as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_MSC);
            let mut msc_bits = [0u8; (MSC_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_MSC as u32, msc_bits.len() as u32),
                msc_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=MSC_MAX {
                    if bit_is_set(&msc_bits, code) {
                        libc::ioctl(ufd, UI_SET_MSCBIT, code as libc::c_int);
                    }
                }
            }
        }

        if bit_is_set(&ev_bits, EV_SW as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_SW);
            let mut sw_bits = [0u8; (SW_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_SW as u32, sw_bits.len() as u32),
                sw_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=SW_MAX {
                    if bit_is_set(&sw_bits, code) {
                        libc::ioctl(ufd, UI_SET_SWBIT, code as libc::c_int);
                    }
                }
            }
        }

        if bit_is_set(&ev_bits, EV_LED as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_LED);
            let mut led_bits = [0u8; (LED_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_LED as u32, led_bits.len() as u32),
                led_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=LED_MAX {
                    if bit_is_set(&led_bits, code) {
                        libc::ioctl(ufd, UI_SET_LEDBIT, code as libc::c_int);
                    }
                }
            }
        }

        if bit_is_set(&ev_bits, EV_SND as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_SND);
            let mut snd_bits = [0u8; (SND_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_SND as u32, snd_bits.len() as u32),
                snd_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=SND_MAX {
                    if bit_is_set(&snd_bits, code) {
                        libc::ioctl(ufd, UI_SET_SNDBIT, code as libc::c_int);
                    }
                }
            }
        }

        if force_feedback && bit_is_set(&ev_bits, EV_FF as usize) {
            libc::ioctl(ufd, UI_SET_EVBIT, EV_FF);
            let mut ff_bits = [0u8; (FF_MAX + 7) / 8 + 1];
            if libc::ioctl(
                source_fd,
                eviocgbit(EV_FF as u32, ff_bits.len() as u32),
                ff_bits.as_mut_ptr(),
            ) >= 0 {
                for code in 0..=FF_MAX {
                    if bit_is_set(&ff_bits, code) {
                        libc::ioctl(ufd, UI_SET_FFBIT, code as libc::c_int);
                    }
                }
            }
        }
    }

    Ok(())
}

fn create_device(ufd: RawFd, setup: &UinputSetup) -> Result<()> {
    unsafe {
        if libc::ioctl(ufd, UI_DEV_SETUP, setup) < 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to configure the uinput device"));
        }
        if libc::ioctl(ufd, UI_DEV_CREATE, 0) < 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to create the uinput device"));
        }
    }

    Ok(())
}

pub(crate) fn setup_uinput_merged(source_fd: RawFd) -> Result<File> {
    let uinput = open_uinput()?;
    let ufd = uinput.as_raw_fd();

    copy_capabilities(source_fd, ufd, true)?;

    unsafe {
        libc::ioctl(ufd, UI_SET_EVBIT, EV_REL);
        libc::ioctl(ufd, UI_SET_RELBIT, REL_WHEEL as libc::c_int);
        libc::ioctl(ufd, UI_SET_RELBIT, REL_HWHEEL as libc::c_int);
        libc::ioctl(ufd, UI_SET_RELBIT, REL_WHEEL_HI_RES as libc::c_int);
        libc::ioctl(ufd, UI_SET_RELBIT, REL_HWHEEL_HI_RES as libc::c_int);
    }

    let mut setup: UinputSetup = unsafe { mem::zeroed() };
    setup.id = SCROLL_DEVICE_ID;
    setup.name[..SCROLL_DEVICE_NAME.len()].copy_from_slice(SCROLL_DEVICE_NAME);
    create_device(ufd, &setup)?;

    std::thread::sleep(std::time::Duration::from_millis(200));
    Ok(uinput)
}

// Creates a uinput device that mirrors the source device exactly, including
// its name, ids and properties, so libinput treats it the same way. Only the
// physical location differs, which is how a clone is told apart.
pub(crate) fn setup_uinput_clone(source_fd: RawFd, phys: &CStr) -> Result<File> {
    let uinput = open_uinput()?;
    let ufd = uinput.as_raw_fd();

    // Force feedback is left out, uinput requires an effect count for it and
    // effects sent to a clone would not reach the source device
    copy_capabilities(source_fd, ufd, false)?;

    let mut setup: UinputSetup = unsafe { mem::zeroed() };

    unsafe {
        let mut prop_bits = [0u8; INPUT_PROP_MAX.div_ceil(8) + 1];
        if libc::ioctl(
            source_fd,
            ioc_read(b'E', 0x09, prop_bits.len() as u32),
            prop_bits.as_mut_ptr(),
        ) >= 0 {
            for prop in 0..=INPUT_PROP_MAX {
                if bit_is_set(&prop_bits, prop) {
                    libc::ioctl(ufd, UI_SET_PROPBIT, prop as libc::c_int);
                }
            }
        }

        if libc::ioctl(source_fd, EVIOCGID, setup.id.as_mut_ptr()) < 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to get id from source device"));
        }

        // Leave the last byte unset so the name stays nul terminated
        if libc::ioctl(
            source_fd,
            ioc_read(b'E', 0x06, (setup.name.len() - 1) as u32),
            setup.name.as_mut_ptr(),
        ) < 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to get name from source device"));
        }

        // A clone that is not marked would be matched by its name and taken
        // over as if it was the source device, so this can not be skipped
        if libc::ioctl(ufd, UI_SET_PHYS, phys.as_ptr()) < 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to set uinput device location"));
        }
    }

    create_device(ufd, &setup)?;

    Ok(uinput)
}

// Resolves the /dev/input/event path of a created uinput device.
pub(crate) fn uinput_event_path(uinput: &File) -> Result<String> {
    let mut sysname = [0u8; 64];
    if unsafe { libc::ioctl(
        uinput.as_raw_fd(),
        ioc_read(b'U', 44, sysname.len() as u32),
        sysname.as_mut_ptr(),
    ) } < 0 {
        return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
            .with_msg("scroll: Failed to get uinput device name"));
    }

    let len = sysname.iter().position(|b| *b == 0).unwrap_or(sysname.len());
    let sysname = String::from_utf8_lossy(&sysname[..len]).into_owned();
    let sys_path = Path::new("/sys/devices/virtual/input").join(&sysname);

    for _ in 0..EVENT_PATH_ATTEMPTS {
        if let Ok(entries) = std::fs::read_dir(&sys_path) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with("event") {
                    return Ok(Path::new("/dev/input").join(&*name)
                        .to_string_lossy().into_owned());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    Err(Error::new(ErrorKind::NotFound)
        .with_msg("scroll: Failed to find uinput event device")
        .with_ctx("sysname", sysname))
}

// Tool keys report what is near the surface of a touch device. They are set
// while a finger hovers, without a touch or a button being held.
fn is_tool_key(code: u16) -> bool {
    (BTN_TOOL_FIRST..=BTN_TOOL_LAST).contains(&code) && code != BTN_TOUCH
        && !BTN_STYLUS_KEYS.contains(&code)
}

const KEY_BITS_LEN: usize = KEY_MAX.div_ceil(8) + 1;

// Reads one bit per key code, the keys the device has or the keys held down
// depending on the request. Nothing is set if the request fails.
fn read_key_bits(fd: RawFd, request: libc::c_ulong) -> [u8; KEY_BITS_LEN] {
    let mut key_bits = [0u8; KEY_BITS_LEN];
    if unsafe { libc::ioctl(fd, request, key_bits.as_mut_ptr()) } < 0 {
        key_bits.fill(0);
    }

    key_bits
}

fn read_keys_down(fd: RawFd) -> [u8; KEY_BITS_LEN] {
    read_key_bits(fd, ioc_read(b'E', 0x18, KEY_BITS_LEN as u32))
}

// Blocks until no button or touch is held on the device. Grabbing a device
// while something is held would leave it stuck for everything else reading
// it. Returns false if cancelled first.
pub(crate) fn wait_released(fd: RawFd, cancel: &CancellationToken) -> bool {
    while !cancel.is_cancelled() {
        let down = read_keys_down(fd);
        if (0..=KEY_MAX as u16).all(|code| {
            !bit_is_set(&down, code as usize) || is_tool_key(code)
        }) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    false
}

// State of a device, as needed to bring a clone in step with it.
pub(crate) struct DeviceState {
    // Every key the device has, with one if it is held down
    pub keys: Vec<(u16, i32)>,
    // Current value of every axis that is not tracked per touch slot
    pub axes: Vec<(u16, i32)>,
    pub touch: Option<TouchState>,
}

pub(crate) struct TouchState {
    pub slot: usize,
    pub x_range: (i32, i32),
    pub y_range: (i32, i32),
    // Per axis code, the current value of every slot
    pub axes: Vec<(u16, Vec<i32>)>,
}

impl TouchState {
    pub fn positions(&self) -> Vec<(i32, i32)> {
        let axis = |code: u16| self.axes.iter()
            .find(|(c, _)| *c == code)
            .map(|(_, values)| values.as_slice())
            .unwrap_or(&[]);
        let x = axis(ABS_MT_POSITION_X);
        let y = axis(ABS_MT_POSITION_Y);

        x.iter().copied().zip(y.iter().copied()).collect()
    }
}

fn read_absinfo(source_fd: RawFd, code: u16) -> Option<AbsInfo> {
    let mut info: AbsInfo = unsafe { mem::zeroed() };
    if unsafe { libc::ioctl(source_fd, eviocgabs(code as u32), &mut info) } < 0 {
        return None;
    }

    Some(info)
}

pub(crate) fn read_device_state(source_fd: RawFd) -> DeviceState {
    let mut abs_bits = [0u8; ABS_MAX.div_ceil(8) + 1];
    if unsafe { libc::ioctl(
        source_fd,
        eviocgbit(EV_ABS as u32, abs_bits.len() as u32),
        abs_bits.as_mut_ptr(),
    ) } < 0 {
        abs_bits.fill(0);
    }

    let mut axes = Vec::new();
    for code in 0..ABS_MT_SLOT {
        if bit_is_set(&abs_bits, code as usize)
            && let Some(info) = read_absinfo(source_fd, code)
        {
            axes.push((code, info.value));
        }
    }

    let has = read_key_bits(source_fd, eviocgbit(EV_KEY as u32, KEY_BITS_LEN as u32));
    let down = read_keys_down(source_fd);
    let keys = (0..=KEY_MAX as u16)
        .filter(|code| bit_is_set(&has, *code as usize))
        .map(|code| (code, bit_is_set(&down, code as usize) as i32))
        .collect();

    DeviceState {
        keys,
        axes,
        touch: read_touch_state(source_fd, &abs_bits),
    }
}

// Reads the touch slot state, None if the device has no slotted touch
// positions.
fn read_touch_state(source_fd: RawFd, abs_bits: &[u8]) -> Option<TouchState> {
    if !bit_is_set(abs_bits, ABS_MT_SLOT as usize)
        || !bit_is_set(abs_bits, ABS_MT_POSITION_X as usize)
        || !bit_is_set(abs_bits, ABS_MT_POSITION_Y as usize)
    {
        return None;
    }

    let slot_info = read_absinfo(source_fd, ABS_MT_SLOT)?;
    let x_info = read_absinfo(source_fd, ABS_MT_POSITION_X)?;
    let y_info = read_absinfo(source_fd, ABS_MT_POSITION_Y)?;

    if slot_info.maximum < 0 || slot_info.maximum as usize >= MAX_SLOTS {
        return None;
    }
    let slots = slot_info.maximum as usize + 1;

    // The tracking id goes first, it starts or ends the touch that the other
    // axes of the slot belong to
    let codes = std::iter::once(ABS_MT_TRACKING_ID)
        .chain((ABS_MT_FIRST..=ABS_MT_LAST).filter(|code| *code != ABS_MT_TRACKING_ID));

    let mut axes = Vec::new();
    for code in codes {
        if !bit_is_set(abs_bits, code as usize) {
            continue;
        }

        // Request layout is the axis code followed by one value per slot
        let mut request = vec![0i32; slots + 1];
        request[0] = code as i32;
        if unsafe { libc::ioctl(
            source_fd,
            ioc_read(b'E', 0x0a, (request.len() * mem::size_of::<i32>()) as u32),
            request.as_mut_ptr(),
        ) } < 0 {
            return None;
        }

        axes.push((code, request.split_off(1)));
    }

    Some(TouchState {
        slot: (slot_info.value.max(0) as usize).min(slots - 1),
        x_range: (x_info.minimum, x_info.maximum),
        y_range: (y_info.minimum, y_info.maximum),
        axes,
    })
}

// Writes the whole device state into a cloned device. The kernel only passes
// on values that differ from what a device holds, so this only changes what
// is out of step. It is needed before the first event, a device does not
// report a value that is unchanged for it but may be new to the clone, and
// again whenever events from the device were lost.
pub(crate) fn write_device_state(uinput: &File, state: &DeviceState) -> Result<()> {
    let event = |type_: u16, code: u16, value: i32| InputEvent {
        type_,
        code,
        value,
        ..Default::default()
    };

    let mut events = Vec::new();
    for (code, value) in &state.keys {
        events.push(event(EV_KEY as u16, *code, *value));
    }
    for (code, value) in &state.axes {
        events.push(event(EV_ABS as u16, *code, *value));
    }

    if let Some(ref touch) = state.touch {
        let slots = touch.axes.iter().map(|(_, values)| values.len()).max().unwrap_or(0);
        for slot in 0..slots {
            events.push(event(EV_ABS as u16, ABS_MT_SLOT, slot as i32));
            for (code, values) in &touch.axes {
                if let Some(value) = values.get(slot) {
                    events.push(event(EV_ABS as u16, *code, *value));
                }
            }
        }

        // Leave the clone on the slot the source will report into next
        events.push(event(EV_ABS as u16, ABS_MT_SLOT, touch.slot as i32));
    }

    // Also ends a frame that was only written in part
    events.push(event(EV_SYN, SYN_REPORT, 0));

    write_events(uinput, &events)
}

pub(crate) fn has_rel_code(source_fd: RawFd, code: u16) -> bool {
    let mut rel_bits = [0u8; REL_MAX.div_ceil(8) + 1];
    if unsafe { libc::ioctl(
        source_fd,
        eviocgbit(EV_REL as u32, rel_bits.len() as u32),
        rel_bits.as_mut_ptr(),
    ) } < 0 {
        return false;
    }

    bit_is_set(&rel_bits, code as usize)
}

pub(crate) fn write_events(mut file: &File, events: &[InputEvent]) -> Result<()> {
    let bytes = unsafe {
        std::slice::from_raw_parts(events.as_ptr() as *const u8, mem::size_of_val(events))
    };

    file.write_all(bytes).map_err(|e| {
        Error::wrap(e, ErrorKind::Write)
            .with_msg("scroll: Failed to write event to uinput")
    })
}

#[derive(Clone)]
pub struct SharedUinput {
    inner: Arc<Mutex<File>>,
}

impl SharedUinput {
    pub fn new(source_fd: RawFd) -> Result<Self> {
        let file = setup_uinput_merged(source_fd)?;
        Ok(Self {
            inner: Arc::new(Mutex::new(file)),
        })
    }

    #[allow(unused)]
    pub fn write_event(&self, event: &InputEvent) -> Result<()> {
        let bytes: [u8; mem::size_of::<InputEvent>()] = unsafe { mem::transmute(*event) };
        let mut guard = self.inner.lock().map_err(|_| {
            Error::new(ErrorKind::Exec)
                .with_msg("scroll: Failed to acquire uinput lock")
        })?;
        (&mut *guard).write_all(&bytes).map_err(|e| {
            Error::wrap(e, ErrorKind::Write)
                .with_msg("scroll: Failed to write event to uinput")
        })
    }

    pub fn write_raw(&self, bytes: &[u8]) -> Result<()> {
        let mut guard = self.inner.lock().map_err(|_| {
            Error::new(ErrorKind::Exec)
                .with_msg("scroll: Failed to acquire uinput lock")
        })?;
        (&mut *guard).write_all(bytes).map_err(|e| {
            Error::wrap(e, ErrorKind::Write)
                .with_msg("scroll: Failed to write event to uinput")
        })
    }
}
