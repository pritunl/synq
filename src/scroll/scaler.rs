use super::constants::{
    EV_SYN,
    EV_REL,
    EV_ABS,
    REL_WHEEL,
    REL_HWHEEL,
    REL_WHEEL_HI_RES,
    REL_HWHEEL_HI_RES,
    SYN_REPORT,
    ABS_MT_SLOT,
    ABS_MT_TRACKING_ID,
    ABS_MT_POSITION_X,
    ABS_MT_POSITION_Y,
};
use super::event::InputEvent;

const TYPE_REL: u16 = EV_REL as u16;
const TYPE_ABS: u16 = EV_ABS as u16;

// High resolution wheel units in one wheel click
const WHEEL_CLICK: i32 = 120;

// Multitouch layout of the device being scaled, with the position each slot
// currently holds.
pub(crate) struct TouchLayout {
    pub slot: usize,
    pub positions: Vec<(i32, i32)>,
    pub x_range: (i32, i32),
    pub y_range: (i32, i32),
}

// One position axis of one touch. The device reports `real`, the output
// device is sent `virt`. They match until scroll motion is scaled, then
// `virt` trails behind for the rest of that touch.
#[derive(Clone, Copy)]
struct Axis {
    real: i32,
    virt: f64,
    fresh: bool,
}

impl Axis {
    fn new(value: i32) -> Self {
        Self {
            real: value,
            virt: value as f64,
            fresh: false,
        }
    }

    // Starts a new touch on this axis. Returns the position to send when the
    // output is left holding a different position than the device. The device
    // will not report its position again if the new touch lands on the same
    // spot the last one ended on.
    fn begin(&mut self) -> Option<i32> {
        let stale = self.virt.round() as i32 != self.real;
        self.virt = self.real as f64;
        self.fresh = true;

        stale.then_some(self.real)
    }

    fn update(&mut self, value: i32, scale: f64, range: (i32, i32)) -> i32 {
        if self.fresh {
            self.virt = value as f64;
            self.fresh = false;
        } else {
            self.virt += (value as f64 - self.real as f64) * scale;
        }
        if range.0 < range.1 {
            self.virt = self.virt.clamp(range.0 as f64, range.1 as f64);
        }
        self.real = value;

        self.virt.round() as i32
    }
}

struct Wheel {
    hi_res: bool,
    remainder: f64,
    clicks: i32,
    // Clicks and high resolution events seen in the current frame
    frame_clicks: i32,
    frame_hi_res: bool,
}

impl Wheel {
    fn new(hi_res: bool) -> Self {
        Self {
            hi_res,
            remainder: 0.0,
            clicks: 0,
            frame_clicks: 0,
            frame_hi_res: false,
        }
    }

    // Scales to whole units, carrying the fraction over to the next event
    fn scale(&mut self, value: i32, modifier: f64) -> i32 {
        self.remainder += value as f64 * modifier;
        let whole = self.remainder.trunc();
        self.remainder -= whole;

        whole as i32
    }

    fn hi_res_event(
        &mut self,
        event: &InputEvent,
        click_code: u16,
        modifier: f64,
        out: &mut Vec<InputEvent>,
    ) {
        self.frame_hi_res = true;

        let value = self.scale(event.value, modifier);
        if value == 0 {
            return;
        }
        out.push(InputEvent { value, ..*event });

        self.clicks += value;
        let clicks = self.clicks / WHEEL_CLICK;
        if clicks != 0 {
            self.clicks -= clicks * WHEEL_CLICK;
            out.push(InputEvent { code: click_code, value: clicks, ..*event });
        }
    }

    fn click_event(&mut self, event: &InputEvent, modifier: f64, out: &mut Vec<InputEvent>) {
        // With a high resolution axis the clicks are rebuilt from it, the
        // click is kept until the end of the frame shows the axis was used
        if self.hi_res {
            self.frame_clicks += event.value;
            return;
        }

        let value = self.scale(event.value, modifier);
        if value != 0 {
            out.push(InputEvent { value, ..*event });
        }
    }

    // Ends a frame. Some devices have the high resolution axis but only
    // report clicks, the high resolution event is then made from the clicks
    // so the wheel is still scaled in fractions of a click.
    fn end_frame(
        &mut self,
        report: &InputEvent,
        hi_res_code: u16,
        click_code: u16,
        modifier: f64,
        out: &mut Vec<InputEvent>,
    ) {
        if self.frame_clicks != 0 && !self.frame_hi_res {
            let event = InputEvent {
                type_: TYPE_REL,
                code: hi_res_code,
                value: self.frame_clicks.saturating_mul(WHEEL_CLICK),
                ..*report
            };
            self.hi_res_event(&event, click_code, modifier, out);
        }

        self.frame_clicks = 0;
        self.frame_hi_res = false;
    }
}

// Rewrites the event stream of a scroll device so scrolling is scaled by a
// modifier. The caller decides per event if wheel events are scaled and if
// touch motion is scaled. Touch motion should only be scaled during a finger
// scroll, leaving pointer motion and gestures untouched.
pub(crate) struct ScrollScaler {
    modifier: f64,
    slot: usize,
    slots: Vec<[Axis; 2]>,
    ranges: [(i32, i32); 2],
    wheel: Wheel,
    hwheel: Wheel,
}

impl ScrollScaler {
    pub fn new(modifier: f64, wheel_hi_res: bool, hwheel_hi_res: bool) -> Self {
        Self {
            modifier,
            slot: 0,
            slots: Vec::new(),
            ranges: [(0, 0), (0, 0)],
            wheel: Wheel::new(wheel_hi_res),
            hwheel: Wheel::new(hwheel_hi_res),
        }
    }

    // Takes the touch positions the device holds, None for a device without
    // touch slots. The output device has to be set to the same positions,
    // any offset built up while scaling is dropped.
    pub fn sync_touch(&mut self, touch: Option<TouchLayout>) {
        self.slots.clear();

        match touch {
            Some(touch) => {
                self.slot = touch.slot;
                self.slots.extend(touch.positions.iter()
                    .map(|(x, y)| [Axis::new(*x), Axis::new(*y)]));
                self.ranges = [touch.x_range, touch.y_range];
            }
            None => {
                self.slot = 0;
                self.ranges = [(0, 0), (0, 0)];
            }
        }
    }

    pub fn process(
        &mut self,
        event: &InputEvent,
        scale_wheel: bool,
        scale_touch: bool,
        out: &mut Vec<InputEvent>,
    ) {
        match (event.type_, event.code) {
            (EV_SYN, SYN_REPORT) => {
                for slot in &mut self.slots {
                    slot[0].fresh = false;
                    slot[1].fresh = false;
                }
                self.wheel.end_frame(
                    event, REL_WHEEL_HI_RES, REL_WHEEL, self.modifier, out);
                self.hwheel.end_frame(
                    event, REL_HWHEEL_HI_RES, REL_HWHEEL, self.modifier, out);
                out.push(*event);
            }
            (TYPE_ABS, ABS_MT_SLOT) => {
                self.slot = event.value.max(0) as usize;
                out.push(*event);
            }
            (TYPE_ABS, ABS_MT_TRACKING_ID) => {
                out.push(*event);
                if event.value >= 0 && let Some(slot) = self.slots.get_mut(self.slot) {
                    let codes = [ABS_MT_POSITION_X, ABS_MT_POSITION_Y];
                    for (axis, code) in slot.iter_mut().zip(codes) {
                        if let Some(value) = axis.begin() {
                            out.push(InputEvent { code, value, ..*event });
                        }
                    }
                }
            }
            (TYPE_ABS, ABS_MT_POSITION_X) => self.position(0, event, scale_touch, out),
            (TYPE_ABS, ABS_MT_POSITION_Y) => self.position(1, event, scale_touch, out),
            // Wheel events that are not scaled fall through unchanged, clicks
            // are only rebuilt from the high resolution axis while scaling
            (TYPE_REL, REL_WHEEL_HI_RES) if scale_wheel => {
                self.wheel.hi_res_event(event, REL_WHEEL, self.modifier, out);
            }
            (TYPE_REL, REL_WHEEL) if scale_wheel => {
                self.wheel.click_event(event, self.modifier, out);
            }
            (TYPE_REL, REL_HWHEEL_HI_RES) if scale_wheel => {
                self.hwheel.hi_res_event(event, REL_HWHEEL, self.modifier, out);
            }
            (TYPE_REL, REL_HWHEEL) if scale_wheel => {
                self.hwheel.click_event(event, self.modifier, out);
            }
            _ => out.push(*event),
        }
    }

    fn position(
        &mut self,
        index: usize,
        event: &InputEvent,
        scale_touch: bool,
        out: &mut Vec<InputEvent>,
    ) {
        let scale = if scale_touch { self.modifier } else { 1.0 };
        let range = self.ranges[index];

        let value = match self.slots.get_mut(self.slot) {
            Some(slot) => slot[index].update(event.value, scale, range),
            None => event.value,
        };
        out.push(InputEvent { value, ..*event });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(type_: u16, code: u16, value: i32) -> InputEvent {
        InputEvent {
            type_,
            code,
            value,
            ..Default::default()
        }
    }

    fn abs(code: u16, value: i32) -> InputEvent {
        event(TYPE_ABS, code, value)
    }

    fn rel(code: u16, value: i32) -> InputEvent {
        event(TYPE_REL, code, value)
    }

    fn syn() -> InputEvent {
        event(EV_SYN, SYN_REPORT, 0)
    }

    fn layout(positions: Vec<(i32, i32)>) -> Option<TouchLayout> {
        Some(TouchLayout {
            slot: 0,
            positions,
            x_range: (0, 1000),
            y_range: (0, 1000),
        })
    }

    fn touchpad(modifier: f64) -> ScrollScaler {
        let mut scaler = ScrollScaler::new(modifier, false, false);
        scaler.sync_touch(layout(vec![(0, 0); 2]));
        scaler
    }

    // Runs events with wheel scaling on, touch scaling as given
    fn run(
        scaler: &mut ScrollScaler,
        events: &[InputEvent],
        scale_touch: bool,
    ) -> Vec<(u16, u16, i32)> {
        let mut out = Vec::new();
        for event in events {
            scaler.process(event, true, scale_touch, &mut out);
        }
        values(&out)
    }

    fn values(events: &[InputEvent]) -> Vec<(u16, u16, i32)> {
        events.iter().map(|e| (e.type_, e.code, e.value)).collect()
    }

    #[test]
    fn touch_passes_through_when_not_scrolling() {
        let mut scaler = touchpad(0.5);
        let events = [
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, 7),
            abs(ABS_MT_POSITION_X, 400),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
            abs(ABS_MT_POSITION_X, 420),
            abs(ABS_MT_POSITION_Y, 360),
            syn(),
            abs(ABS_MT_TRACKING_ID, -1),
            syn(),
        ];

        assert_eq!(run(&mut scaler, &events, false), values(&events));
    }

    #[test]
    fn touch_motion_scaled_while_scrolling() {
        let mut scaler = touchpad(0.5);
        run(&mut scaler, &[
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_X, 400),
            abs(ABS_MT_POSITION_Y, 300),
            abs(ABS_MT_SLOT, 1),
            abs(ABS_MT_TRACKING_ID, 2),
            abs(ABS_MT_POSITION_X, 600),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
        ], false);

        let out = run(&mut scaler, &[
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_POSITION_Y, 400),
            abs(ABS_MT_SLOT, 1),
            abs(ABS_MT_POSITION_Y, 400),
            syn(),
        ], true);

        assert_eq!(out, values(&[
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_POSITION_Y, 350),
            abs(ABS_MT_SLOT, 1),
            abs(ABS_MT_POSITION_Y, 350),
            syn(),
        ]));
    }

    #[test]
    fn touch_continues_without_jump_after_scroll() {
        let mut scaler = touchpad(0.5);
        run(&mut scaler, &[
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
        ], false);
        run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 500), syn()], true);

        // Scroll ended with the finger still down, motion is one to one again
        // from where the output was left
        let out = run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 510), syn()], false);

        assert_eq!(out, values(&[abs(ABS_MT_POSITION_Y, 410), syn()]));
    }

    #[test]
    fn touch_fractions_accumulate() {
        let mut scaler = touchpad(0.5);
        run(&mut scaler, &[
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
        ], false);

        let mut last = 0;
        for y in 301..=310 {
            let out = run(&mut scaler, &[abs(ABS_MT_POSITION_Y, y), syn()], true);
            last = out[0].2;
        }

        assert_eq!(last, 305);
    }

    #[test]
    fn new_touch_starts_at_real_position() {
        let mut scaler = touchpad(0.5);
        run(&mut scaler, &[
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_X, 400),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
        ], false);
        run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 500), syn()], true);
        run(&mut scaler, &[abs(ABS_MT_TRACKING_ID, -1), syn()], true);

        // The next touch lands where the last one ended, so the device does
        // not report Y again, and the output must be moved to it. Still
        // scrolling here to check the new position is not scaled.
        let out = run(&mut scaler, &[
            abs(ABS_MT_TRACKING_ID, 2),
            abs(ABS_MT_POSITION_X, 450),
            syn(),
        ], true);

        assert_eq!(out, values(&[
            abs(ABS_MT_TRACKING_ID, 2),
            abs(ABS_MT_POSITION_Y, 500),
            abs(ABS_MT_POSITION_X, 450),
            syn(),
        ]));

        // Later motion of that touch is scaled from its real position
        let out = run(&mut scaler, &[abs(ABS_MT_POSITION_X, 470), syn()], true);

        assert_eq!(out, values(&[abs(ABS_MT_POSITION_X, 460), syn()]));
    }

    #[test]
    fn touch_clamped_to_axis_range() {
        let mut scaler = touchpad(2.0);
        run(&mut scaler, &[
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_Y, 800),
            syn(),
        ], false);

        let out = run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 950), syn()], true);
        assert_eq!(out[0].2, 1000);

        // Motion back from the edge registers immediately
        let out = run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 940), syn()], true);
        assert_eq!(out[0].2, 980);
    }

    #[test]
    fn touch_without_layout_passes_through() {
        let mut scaler = ScrollScaler::new(0.5, false, false);
        let events = [
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
            abs(ABS_MT_POSITION_Y, 400),
            syn(),
        ];

        assert_eq!(run(&mut scaler, &events, true), values(&events));
    }

    #[test]
    fn touch_sync_drops_offset() {
        let mut scaler = touchpad(0.5);
        run(&mut scaler, &[
            abs(ABS_MT_TRACKING_ID, 1),
            abs(ABS_MT_POSITION_Y, 300),
            syn(),
        ], false);
        run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 500), syn()], true);

        // The output was at 400, after a sync both sides are at the position
        // the device holds and motion continues from there
        scaler.sync_touch(layout(vec![(0, 520), (0, 0)]));
        let out = run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 540), syn()], true);

        assert_eq!(out, values(&[abs(ABS_MT_POSITION_Y, 530), syn()]));

        // A device without touch slots passes positions through
        scaler.sync_touch(None);
        let out = run(&mut scaler, &[abs(ABS_MT_POSITION_Y, 600), syn()], true);

        assert_eq!(out, values(&[abs(ABS_MT_POSITION_Y, 600), syn()]));
    }

    #[test]
    fn wheel_hi_res_scaled_with_clicks_rebuilt() {
        let mut scaler = ScrollScaler::new(0.5, true, false);

        // Each device click is 120 units with a click event, at half speed
        // the output clicks once for every two
        let click = [rel(REL_WHEEL_HI_RES, 120), rel(REL_WHEEL, 1), syn()];

        assert_eq!(
            run(&mut scaler, &click, false),
            values(&[rel(REL_WHEEL_HI_RES, 60), syn()]),
        );
        assert_eq!(
            run(&mut scaler, &click, false),
            values(&[rel(REL_WHEEL_HI_RES, 60), rel(REL_WHEEL, 1), syn()]),
        );
    }

    #[test]
    fn wheel_hi_res_keeps_fractions() {
        let mut scaler = ScrollScaler::new(0.5, true, false);

        let mut total = 0;
        for _ in 0..5 {
            for (_, code, value) in run(&mut scaler, &[rel(REL_WHEEL_HI_RES, -15)], false) {
                assert_eq!(code, REL_WHEEL_HI_RES);
                total += value;
            }
        }

        assert_eq!(total, -37);
    }

    #[test]
    fn wheel_passes_through_when_not_scaled() {
        let mut scaler = ScrollScaler::new(0.5, true, false);

        // A wheel that reports part of a click at a time, with its own
        // timing for the click events. None of it may be rewritten, not even
        // after scaling has left a remainder behind.
        run(&mut scaler, &[rel(REL_WHEEL_HI_RES, 45), syn()], false);

        let events = [
            rel(REL_WHEEL, 1),
            rel(REL_WHEEL_HI_RES, 60),
            syn(),
            rel(REL_WHEEL_HI_RES, 60),
            syn(),
            rel(REL_HWHEEL, -1),
            rel(REL_HWHEEL_HI_RES, -120),
            syn(),
        ];

        let mut out = Vec::new();
        for event in &events {
            scaler.process(event, false, false, &mut out);
        }

        assert_eq!(values(&out), values(&events));
    }

    #[test]
    fn wheel_hi_res_made_from_clicks_when_missing() {
        let mut scaler = ScrollScaler::new(0.5, true, true);

        // The device has the high resolution axes but only reports clicks
        let click = [rel(REL_WHEEL, -1), syn()];

        assert_eq!(
            run(&mut scaler, &click, false),
            values(&[rel(REL_WHEEL_HI_RES, -60), syn()]),
        );
        assert_eq!(
            run(&mut scaler, &click, false),
            values(&[rel(REL_WHEEL_HI_RES, -60), rel(REL_WHEEL, -1), syn()]),
        );

        // Nothing is made up for a frame that did report the axis, in either
        // order, or for a frame without wheel events
        let events = [
            rel(REL_HWHEEL, 1),
            rel(REL_HWHEEL_HI_RES, 120),
            syn(),
            rel(REL_HWHEEL_HI_RES, 120),
            rel(REL_HWHEEL, 1),
            syn(),
            syn(),
        ];

        assert_eq!(run(&mut scaler, &events, false), values(&[
            rel(REL_HWHEEL_HI_RES, 60),
            syn(),
            rel(REL_HWHEEL_HI_RES, 60),
            rel(REL_HWHEEL, 1),
            syn(),
            syn(),
        ]));
    }

    #[test]
    fn wheel_clicks_scaled_without_hi_res() {
        let mut scaler = ScrollScaler::new(0.5, false, false);
        let click = [rel(REL_HWHEEL, 1), syn()];

        assert_eq!(run(&mut scaler, &click, false), values(&[syn()]));
        assert_eq!(run(&mut scaler, &click, false), values(&click));
    }
}
