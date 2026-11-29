use tokio_util::sync::CancellationToken;

use crate::errors::{error, info, trace};
use crate::errors::{Error, ErrorKind, Result};
use crate::config::Config;
use crate::scroll::{
    ScrollReceiver, ScrollBlocker, ScrollSender, ScrollSource, ScrollInterceptor,
    SharedUinput, resolve_devices,
};
use crate::transport::{Transport, ScrollInjectRx, ActiveState};
use crate::synq::{ScrollEvent, ScrollSource as ProtoScrollSource};

fn send_scroll_event(
    transport: &Transport,
    source: ScrollSource,
    delta_x: f64,
    delta_y: f64,
    scroll_reverse: bool,
    scroll_modifier: f64,
) {
    let (delta_x, delta_y) = if scroll_reverse {
        (-delta_x * scroll_modifier, -delta_y * scroll_modifier)
    } else {
        (delta_x * scroll_modifier, delta_y * scroll_modifier)
    };

    trace!(
        source = ?source,
        delta_x = delta_x,
        delta_y = delta_y,
        "Scroll event",
    );

    let proto_source = match source {
        ScrollSource::Wheel => ProtoScrollSource::Wheel,
        ScrollSource::Finger => ProtoScrollSource::Finger,
        ScrollSource::Continuous => ProtoScrollSource::Continuous,
    };

    let scroll_event = ScrollEvent {
        source: proto_source.into(),
        delta_x,
        delta_y,
    };

    let _ = transport.send_scroll(scroll_event);
}

pub(crate) fn run_scroll_source(
    device_path: String,
    transport: Transport,
    scroll_reverse: bool,
    scroll_modifier: f64,
    scroll_modifier_host: f64,
    cancel: CancellationToken,
) {
    // The host scrolls straight from the device unless its speed is changed,
    // only then does the device have to be taken over
    if scroll_modifier_host != 1.0 && run_scroll_intercept(
        &device_path,
        &transport,
        scroll_reverse,
        scroll_modifier,
        scroll_modifier_host,
        &cancel,
    ) {
        return;
    }

    let mut receiver = match ScrollReceiver::new(&device_path) {
        Ok(r) => r,
        Err(e) => {
            let e = Error::wrap(e, ErrorKind::Exec)
                .with_msg("daemon: Failed to create scroll receiver")
                .with_ctx("device", &device_path);
            error(&e);
            return;
        }
    };
    info!("Started scroll receiver on {}", device_path);

    while !cancel.is_cancelled() {
        match receiver.read_event() {
            Ok(Some(event)) => {
                send_scroll_event(
                    &transport,
                    event.source,
                    event.delta_x,
                    event.delta_y,
                    scroll_reverse,
                    scroll_modifier,
                );
            }
            Ok(None) => {}
            Err(e) => {
                let e = Error::wrap(e, ErrorKind::Read)
                    .with_msg("daemon: Scroll receiver error")
                    .with_ctx("device", &device_path);
                error(&e);
                return;
            }
        }
    }
}

// Runs the scroll source with the device taken over so host scrolling is
// scaled. Returns false if the device could not be taken over and the plain
// receiver should be used instead.
fn run_scroll_intercept(
    device_path: &str,
    transport: &Transport,
    scroll_reverse: bool,
    scroll_modifier: f64,
    scroll_modifier_host: f64,
    cancel: &CancellationToken,
) -> bool {
    let mut interceptor = match ScrollInterceptor::new(
        device_path,
        scroll_modifier_host,
        transport.active_state().clone(),
        cancel,
    ) {
        Ok(i) => i,
        Err(e) => {
            if e.is_kind(ErrorKind::Cancelled) {
                return true;
            }
            let e = Error::wrap(e, ErrorKind::Exec)
                .with_msg("daemon: Failed to create scroll interceptor")
                .with_ctx("device", device_path);
            error(&e);
            return false;
        }
    };
    info!("Started scroll interceptor on {}", device_path);

    let result = interceptor.run(cancel, |event| {
        send_scroll_event(
            transport,
            event.source,
            event.delta_x,
            event.delta_y,
            scroll_reverse,
            scroll_modifier,
        );
    });

    if let Err(e) = result {
        let e = Error::wrap(e, ErrorKind::Exec)
            .with_msg("daemon: Scroll interceptor error")
            .with_ctx("device", device_path);
        error(&e);
    }

    true
}

pub(crate) fn run_scroll_inject(
    rx: ScrollInjectRx,
    uinput: SharedUinput,
    transport: Transport,
) {
    let mut sender = ScrollSender::new(uinput, transport);
    info!("Started scroll sender");

    while let Some(event) = rx.recv() {
        if let Err(e) = sender.send(event.delta_x, event.delta_y) {
            let e = Error::wrap(e, ErrorKind::Exec)
                .with_msg("daemon: Failed to send scroll event");
            error(&e);
        }
    }
}

pub(crate) fn run_scroll_blocker(
    device_path: String,
    uinput: SharedUinput,
    active_state: ActiveState,
    transport: Transport,
    cancel: CancellationToken,
) {
    let on_scroll: Box<dyn Fn() + Send> = Box::new(move || {
        transport.send_activate_request();
    });

    let mut blocker = match ScrollBlocker::new(
        &device_path,
        uinput,
        active_state,
        Some(on_scroll),
    ) {
        Ok(b) => b,
        Err(e) => {
            let e = Error::wrap(e, ErrorKind::Exec)
                .with_msg("daemon: Failed to start scroll blocker")
                .with_ctx("device", &device_path);
            error(&e);
            return;
        }
    };

    info!("Started scroll blocker on {}", device_path);

    if let Err(e) = blocker.run(cancel) {
        let e = Error::wrap(e, ErrorKind::Exec)
            .with_msg("daemon: Scroll blocker error")
            .with_ctx("device", &device_path);
        error(&e);
    }
}

pub(crate) fn run_scroll_blockers(
    config: &Config,
    transport: Transport,
) -> Result<()> {
    let scroll_inject_rx = transport.take_scroll_inject_rx();

    let blocker_devices = resolve_devices(
        &config.server.scroll_input_devices)?;

    let first_device_path = blocker_devices.first()
        .map(|d| d.path.clone())
        .ok_or_else(|| Error::new(ErrorKind::Invalid)
            .with_msg("daemon: No scroll input devices configured"))?;

    let source_file = std::fs::OpenOptions::new()
        .read(true)
        .open(&first_device_path)
        .map_err(|e| Error::wrap(e, ErrorKind::Read)
            .with_msg("daemon: Failed to open scroll device for uinput setup")
            .with_ctx("path", &first_device_path))?;
    let source_fd = std::os::unix::io::AsRawFd::as_raw_fd(&source_file);

    let shared_uinput = SharedUinput::new(source_fd)
        .map_err(|e| Error::wrap(e, ErrorKind::Exec)
            .with_msg("daemon: Failed to create shared uinput device"))?;

    drop(source_file);

    if let Some(rx) = scroll_inject_rx {
        tokio::task::spawn_blocking({
            let shared_uinput = shared_uinput.clone();
            let transport = transport.clone();

            move || {
                run_scroll_inject(rx, shared_uinput, transport);
            }
        });
    }

    let cancel = transport.cancel_token();
    for device in blocker_devices {
        tokio::task::spawn_blocking({
            let cancel = cancel.clone();
            let active_state = transport.active_state().clone();
            let transport = transport.clone();
            let shared_uinput = shared_uinput.clone();

            move || {
                run_scroll_blocker(
                    device.path,
                    shared_uinput,
                    active_state,
                    transport,
                    cancel,
                );
            }
        });
    }

    Ok(())
}
