use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::mem;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::errors::trace;
use crate::errors::{Error, ErrorKind, Result};
use crate::transport::ActiveState;
use super::constants::{
    EVIOCGRAB,
    EV_SYN,
    EV_REL,
    REL_X,
    REL_Y,
    REL_WHEEL,
    REL_HWHEEL,
    REL_WHEEL_HI_RES,
    REL_HWHEEL_HI_RES,
    SYN_REPORT,
    SYN_DROPPED,
    CAPTURE_DEVICE_PHYS,
    OUTPUT_DEVICE_PHYS,
    ScrollSource,
};
use super::event::{InputEvent, ScrollEvent};
use super::receiver::ScrollReceiver;
use super::scaler::{ScrollScaler, TouchLayout};
use super::utils::{
    setup_uinput_clone,
    uinput_event_path,
    wait_released,
    read_device_state,
    write_device_state,
    has_rel_code,
    write_events,
};

const EVENT_SIZE: usize = mem::size_of::<InputEvent>();
// Events taken in one read, enough to empty the queue of most devices
const READ_EVENTS: usize = 256;

// Takes over a scroll device on the scroll source so its scroll speed can be
// changed for the host as well. The device is grabbed and replaced by two
// clones. The output clone gets the events with scrolling scaled and is what
// the host uses. The capture clone gets the events unchanged and is only read
// here, through libinput, to produce the scroll events sent to peers.
pub struct ScrollInterceptor {
    // Dropped in this order, the device is released last
    receiver: ScrollReceiver,
    output: File,
    capture: File,
    device: File,
    active_state: ActiveState,
    scaler: ScrollScaler,
    scaled: Vec<InputEvent>,
    has_wheel: bool,
    // Pointer motion only leads to scroll events on a device that scrolls by
    // touch or with a button held. For other devices it is left out of the
    // capture clone, which keeps libinput off the path of every mouse motion.
    capture_motion: bool,
    // The last write to the capture clone ended in the middle of a frame
    capture_partial: bool,
    scrolling: bool,
}

// What a read from the device holds.
#[derive(Debug, PartialEq, Eq)]
struct Scan {
    // Events were lost before the read was complete
    dropped: bool,
    // Has events other than pointer motion
    input: bool,
    // Ends in the middle of a frame
    partial: bool,
}

// Runs the events of a read through the scaler, into `scaled`. Stops at the
// first sign of lost events, what was scaled up to there is of no use.
fn scan_events(
    bytes: &[u8],
    scaler: &mut ScrollScaler,
    scale: bool,
    scale_touch: bool,
    scaled: &mut Vec<InputEvent>,
) -> Scan {
    let mut scan = Scan {
        dropped: false,
        input: false,
        partial: false,
    };

    scaled.clear();
    for chunk in bytes.as_chunks::<EVENT_SIZE>().0 {
        let event: InputEvent = unsafe { mem::transmute(*chunk) };

        if event.type_ == EV_SYN && event.code == SYN_DROPPED {
            scan.dropped = true;
            break;
        }

        let report = event.type_ == EV_SYN && event.code == SYN_REPORT;
        let motion = event.type_ == EV_REL as u16
            && (event.code == REL_X || event.code == REL_Y);

        scan.input |= !report && !motion;
        scan.partial = !report;

        scaler.process(&event, scale, scale_touch, scaled);
    }

    scan
}

impl ScrollInterceptor {
    pub fn new(
        device_path: impl AsRef<Path>,
        modifier: f64,
        active_state: ActiveState,
        cancel: &CancellationToken,
    ) -> Result<Self> {
        let path = device_path.as_ref();

        let open_device = || OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| {
                Error::wrap(e, ErrorKind::Read)
                    .with_msg("scroll: Failed to open input device")
                    .with_ctx("path", path.display())
            });

        let probe = open_device()?;

        // The clones are set up before the device is grabbed, the host keeps
        // using the device directly while it picks them up
        let capture = setup_uinput_clone(probe.as_raw_fd(), CAPTURE_DEVICE_PHYS)?;
        let output = setup_uinput_clone(probe.as_raw_fd(), OUTPUT_DEVICE_PHYS)?;

        // The capture clone is grabbed by the receiver so the host does not
        // act on the same input twice
        let capture_path = uinput_event_path(&capture)?;
        let receiver = ScrollReceiver::new_grabbed(&capture_path)?;

        if !wait_released(probe.as_raw_fd(), cancel) {
            return Err(Error::new(ErrorKind::Cancelled)
                .with_msg("scroll: Cancelled waiting for input device")
                .with_ctx("path", path.display()));
        }

        // Opened again for the grab so it starts with nothing queued. The
        // probe has queued every event since it was opened, and the host has
        // already handled those straight from the device.
        let device = open_device()?;
        drop(probe);

        let fd = device.as_raw_fd();

        if unsafe { libc::ioctl(fd, EVIOCGRAB, 1) } != 0 {
            return Err(Error::wrap(std::io::Error::last_os_error(), ErrorKind::Exec)
                .with_msg("scroll: Failed to grab input device")
                .with_ctx("path", path.display()));
        }

        let mut interceptor = Self {
            receiver,
            output,
            capture,
            device,
            active_state,
            scaler: ScrollScaler::new(
                modifier,
                has_rel_code(fd, REL_WHEEL_HI_RES),
                has_rel_code(fd, REL_HWHEEL_HI_RES),
            ),
            scaled: Vec::new(),
            has_wheel: has_rel_code(fd, REL_WHEEL) || has_rel_code(fd, REL_HWHEEL),
            capture_motion: true,
            capture_partial: false,
            scrolling: false,
        };
        interceptor.sync()?;

        Ok(interceptor)
    }

    // Runs until cancelled or the device is removed.
    pub fn run(
        &mut self,
        cancel: &CancellationToken,
        mut on_scroll: impl FnMut(ScrollEvent),
    ) -> Result<()> {
        let mut buf = [0u8; EVENT_SIZE * READ_EVENTS];

        while !cancel.is_cancelled() {
            let mut pfds = [
                libc::pollfd {
                    fd: self.device.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.receiver.poll_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];

            // Sleeps until there is input, removing the device also wakes it
            let ret = unsafe {
                libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1)
            };
            if ret < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::wrap(err, ErrorKind::Read)
                    .with_msg("scroll: Poll failed"));
            }

            let mut captured = false;
            if pfds[0].revents != 0 {
                let len = match (&self.device).read(&mut buf) {
                    Ok(len) => len,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.raw_os_error() == Some(libc::ENODEV) => return Ok(()),
                    Err(e) => {
                        return Err(Error::wrap(e, ErrorKind::Read)
                            .with_msg("scroll: Failed to read input event"));
                    }
                };

                captured = self.forward(&mut buf, len)?;
            }

            // The receiver has new input from the capture clone, or one of
            // its timers ran out, which can start or end a scroll by itself
            if captured || pfds[1].revents != 0 {
                self.read_scroll(&mut on_scroll)?;
            }
        }

        Ok(())
    }

    // Passes on the events read from the device. Returns true if the
    // receiver was given new input.
    fn forward(&mut self, buf: &mut [u8], len: usize) -> Result<bool> {
        let len = len - len % EVENT_SIZE;
        if len == 0 {
            return Ok(false);
        }

        // A peer that is the scroll target relies on the scrolling it gets
        // from the host matching what it is sent, so the host is only scaled
        // while no peer is active
        let scale = !self.active_state.is_peer_active();

        let scan = scan_events(
            &buf[..len],
            &mut self.scaler,
            scale,
            scale && self.scrolling,
            &mut self.scaled,
        );

        if scan.dropped {
            self.resync(buf)?;
            return Ok(true);
        }

        // The host is written first, with nothing ahead of it but the read.
        // The scroll state it is scaled by comes from the receiver, which
        // has not seen these events yet, so a scroll is picked up one read
        // late. That is a single frame unless reads have fallen behind.
        write_events(&self.output, &self.scaled)?;

        // A frame the capture clone has part of is always completed
        if !scan.input && !self.capture_motion && !self.capture_partial {
            return Ok(false);
        }

        (&self.capture).write_all(&buf[..len]).map_err(|e| {
            Error::wrap(e, ErrorKind::Write)
                .with_msg("scroll: Failed to write event to uinput")
        })?;
        self.capture_partial = scan.partial;

        Ok(true)
    }

    // Recovers from events that were lost because the device queued them
    // faster than they were read. What is still queued is older than the
    // state the device is in now, so it is thrown out and the clones are set
    // to that state instead.
    fn resync(&mut self, buf: &mut [u8]) -> Result<()> {
        trace!("Input events dropped, syncing device state");

        loop {
            let mut pfd = libc::pollfd {
                fd: self.device.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };

            if unsafe { libc::poll(&mut pfd, 1, 0) } <= 0 {
                break;
            }
            if !matches!((&self.device).read(buf), Ok(len) if len > 0) {
                break;
            }
        }

        self.sync()
    }

    // Brings both clones and the scaler in step with the device.
    fn sync(&mut self) -> Result<()> {
        let state = read_device_state(self.device.as_raw_fd());

        write_device_state(&self.capture, &state)?;
        write_device_state(&self.output, &state)?;
        self.capture_partial = false;

        self.capture_motion = !self.has_wheel || state.touch.is_some();
        self.scaler.sync_touch(state.touch.map(|touch| TouchLayout {
            slot: touch.slot,
            positions: touch.positions(),
            x_range: touch.x_range,
            y_range: touch.y_range,
        }));

        Ok(())
    }

    fn read_scroll(&mut self, on_scroll: &mut impl FnMut(ScrollEvent)) -> Result<()> {
        self.receiver.dispatch()?;

        while let Some(event) = self.receiver.next_scroll_event() {
            if event.source == ScrollSource::Finger {
                // A finger scroll ends with an event that has no movement
                let scrolling = event.delta_x != 0.0 || event.delta_y != 0.0;
                if scrolling != self.scrolling {
                    trace!(scrolling = scrolling, "Finger scroll state");
                    self.scrolling = scrolling;
                }
            }

            on_scroll(event);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::constants::{EV_KEY, EV_ABS, ABS_MT_POSITION_Y};

    const BTN_LEFT: u16 = 0x110;

    fn event(type_: u16, code: u16, value: i32) -> InputEvent {
        InputEvent {
            type_,
            code,
            value,
            ..Default::default()
        }
    }

    fn rel(code: u16, value: i32) -> InputEvent {
        event(EV_REL as u16, code, value)
    }

    fn syn(code: u16) -> InputEvent {
        event(EV_SYN, code, 0)
    }

    // Scans the events as they would be read from a wheel mouse with
    // scaling on, returns the values of the events it scaled
    fn scan(events: &[InputEvent]) -> (Scan, Vec<(u16, u16, i32)>) {
        let bytes: Vec<u8> = events.iter()
            .flat_map(|e| unsafe { mem::transmute::<InputEvent, [u8; EVENT_SIZE]>(*e) })
            .collect();

        let mut scaler = ScrollScaler::new(0.5, true, false);
        let mut scaled = Vec::new();
        let scan = scan_events(&bytes, &mut scaler, true, false, &mut scaled);

        (scan, scaled.iter().map(|e| (e.type_, e.code, e.value)).collect())
    }

    #[test]
    fn scan_pointer_motion_is_not_input() {
        let (scan, scaled) = scan(&[
            rel(REL_X, 3),
            rel(REL_Y, -1),
            syn(SYN_REPORT),
            rel(REL_X, 2),
            syn(SYN_REPORT),
        ]);

        assert_eq!(scan, Scan { dropped: false, input: false, partial: false });
        assert_eq!(scaled, vec![
            (EV_REL as u16, REL_X, 3),
            (EV_REL as u16, REL_Y, -1),
            (EV_SYN, SYN_REPORT, 0),
            (EV_REL as u16, REL_X, 2),
            (EV_SYN, SYN_REPORT, 0),
        ]);
    }

    #[test]
    fn scan_other_events_are_input() {
        let frames = [
            vec![rel(REL_X, 3), rel(REL_WHEEL_HI_RES, 120), syn(SYN_REPORT)],
            vec![rel(REL_HWHEEL, 1), syn(SYN_REPORT)],
            vec![event(EV_KEY as u16, BTN_LEFT, 1), syn(SYN_REPORT)],
            vec![event(EV_ABS as u16, ABS_MT_POSITION_Y, 300), syn(SYN_REPORT)],
        ];

        for frame in frames {
            let (scan, _) = scan(&frame);
            assert_eq!(scan, Scan { dropped: false, input: true, partial: false });
        }
    }

    #[test]
    fn scan_scales_events() {
        let (_, scaled) = scan(&[rel(REL_WHEEL_HI_RES, 120), syn(SYN_REPORT)]);

        assert_eq!(scaled, vec![
            (EV_REL as u16, REL_WHEEL_HI_RES, 60),
            (EV_SYN, SYN_REPORT, 0),
        ]);
    }

    #[test]
    fn scan_read_ending_inside_frame_is_partial() {
        let (scan, _) = scan(&[rel(REL_X, 3), syn(SYN_REPORT), rel(REL_X, 2)]);

        assert_eq!(scan, Scan { dropped: false, input: false, partial: true });
    }

    #[test]
    fn scan_stops_at_dropped_events() {
        let (scan, scaled) = scan(&[
            rel(REL_X, 3),
            syn(SYN_REPORT),
            syn(SYN_DROPPED),
            rel(REL_WHEEL_HI_RES, 120),
            syn(SYN_REPORT),
        ]);

        assert!(scan.dropped);
        assert_eq!(scaled.len(), 2);
    }
}
