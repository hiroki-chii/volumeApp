mod mouse;

use std::{collections::HashMap, mem::size_of, slice};

use windows::{
    core::{w, Result},
    Win32::{
        Devices::HumanInterfaceDevice::{
            HidP_GetCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps, HidP_Input,
            HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS, HID_USAGE_DIGITIZER_TIP_SWITCH,
            HID_USAGE_DIGITIZER_TOUCH_PAD, HID_USAGE_GENERIC_MOUSE, HID_USAGE_GENERIC_X,
            HID_USAGE_GENERIC_Y, HID_USAGE_PAGE_DIGITIZER, HID_USAGE_PAGE_GENERIC,
            PHIDP_PREPARSED_DATA,
        },
        Foundation::{HANDLE, HWND},
        UI::{
            Input::{
                GetRawInputData, GetRawInputDeviceInfoW, RegisterRawInputDevices, HRAWINPUT,
                RAWINPUTDEVICE, RAWINPUTDEVICE_FLAGS, RAWINPUTHEADER, RAWMOUSE, RIDEV_DEVNOTIFY,
                RIDEV_INPUTSINK, RIDEV_REMOVE, RIDI_PREPARSEDDATA, RID_INPUT, RIM_TYPEHID,
                RIM_TYPEMOUSE,
            },
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GIDC_REMOVAL, HWND_MESSAGE, MSG,
                WINDOW_EX_STYLE, WINDOW_STYLE, WM_INPUT, WM_INPUT_DEVICE_CHANGE,
            },
        },
    },
};

const CONFIDENCE: u16 = 0x47;
const CONTACT_ID: u16 = 0x51;
const CONTACT_COUNT: u16 = 0x54;
const STEP_DISTANCE: f64 = 0.05; // Fraction of the touchpad height per volume step.
const CONTACT_TIMEOUT_MS: u32 = 150;
const BOOST_PIXELS_PER_PAD_HEIGHT: f64 = 400.0; // Additional travel per boost level.
const MOUSE_MOTION_WINDOW_MS: u32 = 80;
const HID_FALLBACK_DELAY_MS: u32 = 32;
pub(super) const MAX_CURSOR_BOOST: u8 = 3;

pub(super) struct TouchpadInput {
    window: HWND,
    devices: HashMap<isize, Option<TouchpadDevice>>,
    buffer: Vec<usize>,
    touchpad_mice: Option<mouse::TouchpadMice>,
    mouse_boost: MouseBoost,
    motion_source: MotionSource,
}

fn raw_input_devices(window: HWND, flags: RAWINPUTDEVICE_FLAGS) -> [RAWINPUTDEVICE; 2] {
    [
        (HID_USAGE_PAGE_DIGITIZER, HID_USAGE_DIGITIZER_TOUCH_PAD),
        (HID_USAGE_PAGE_GENERIC, HID_USAGE_GENERIC_MOUSE),
    ]
    .map(|(page, usage)| RAWINPUTDEVICE {
        usUsagePage: page,
        usUsage: usage,
        dwFlags: flags,
        hwndTarget: window,
    })
}

impl TouchpadInput {
    pub(super) fn new() -> Result<Self> {
        // A message-only window receives background input without taking focus from other apps.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!(""),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        };
        let devices = raw_input_devices(window, RIDEV_INPUTSINK | RIDEV_DEVNOTIFY);
        if let Err(error) =
            unsafe { RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32) }
        {
            let _ = unsafe { DestroyWindow(window) };
            return Err(error);
        }
        Ok(Self {
            window,
            devices: HashMap::new(),
            buffer: Vec::new(),
            touchpad_mice: None,
            mouse_boost: MouseBoost::default(),
            motion_source: MotionSource::default(),
        })
    }

    pub(super) fn handle_message(&mut self, message: &MSG, boost_level: u8) -> Option<i32> {
        if message.hwnd != self.window {
            return None;
        }
        match message.message {
            WM_INPUT => {
                let (steps, movement) = self
                    .read_input(HRAWINPUT(message.lParam.0 as _), message.time, boost_level)
                    .unwrap_or_default();
                // Windows uses DefWindowProc to release foreground raw-input message data.
                unsafe { DefWindowProcW(self.window, WM_INPUT, message.wParam, message.lParam) };
                mouse::move_pointer_relative(movement);
                Some(steps)
            }
            WM_INPUT_DEVICE_CHANGE => {
                self.touchpad_mice = None;
                self.motion_source = MotionSource::default();
                if message.wParam.0 as u32 == GIDC_REMOVAL {
                    self.devices.remove(&message.lParam.0);
                }
                Some(0)
            }
            _ => None,
        }
    }

    fn read_input(
        &mut self,
        input: HRAWINPUT,
        time: u32,
        boost_level: u8,
    ) -> Option<(i32, [i32; 2])> {
        const HEADER_SIZE: usize = size_of::<RAWINPUTHEADER>();
        let mut size = 0;
        if unsafe { GetRawInputData(input, RID_INPUT, None, &mut size, HEADER_SIZE as u32) } != 0 {
            return None;
        }
        self.buffer
            .resize((size as usize).div_ceil(size_of::<usize>()), 0);
        let data = self.buffer.as_mut_ptr();
        let written = unsafe {
            GetRawInputData(
                input,
                RID_INPUT,
                Some(data.cast()),
                &mut size,
                HEADER_SIZE as u32,
            )
        } as usize;
        if written < HEADER_SIZE || written > self.buffer.len() * size_of::<usize>() {
            return None;
        }
        // The machine-word buffer provides alignment for RAWINPUTHEADER and DWORD fields.
        let header = unsafe { data.cast::<RAWINPUTHEADER>().read() };
        if boost_level == 0 {
            self.motion_source = MotionSource::default();
            self.mouse_boost = MouseBoost::default();
        }
        if header.dwType == RIM_TYPEMOUSE.0 {
            if boost_level == 0 || written < HEADER_SIZE + size_of::<RAWMOUSE>() {
                return Some((0, [0; 2]));
            }
            let mouse = unsafe { data.cast::<u8>().add(HEADER_SIZE).cast::<RAWMOUSE>().read() };
            return Some((
                0,
                self.read_mouse_motion(header.hDevice, &mouse, time, boost_level),
            ));
        }
        if header.dwType != RIM_TYPEHID.0 || written < HEADER_SIZE + 8 {
            return None;
        }
        let over_taskbar = super::cursor_position().is_some_and(super::is_point_over_taskbar);
        for device in self.devices.values_mut().flatten() {
            if !over_taskbar {
                device.gesture = Swipe::default();
            }
            if boost_level == 0 {
                device.cursor_boost = CursorBoost::default();
            }
        }
        if !over_taskbar && boost_level == 0 {
            return Some((0, [0; 2]));
        }
        let payload = unsafe { slice::from_raw_parts_mut(data.cast::<u8>(), written) };
        // RAWHID starts with the report size and report count, followed by all report bytes.
        let report_size =
            u32::from_ne_bytes(payload[HEADER_SIZE..HEADER_SIZE + 4].try_into().ok()?) as usize;
        let count =
            u32::from_ne_bytes(payload[HEADER_SIZE + 4..HEADER_SIZE + 8].try_into().ok()?) as usize;
        if report_size == 0 {
            return None;
        }
        let reports = payload
            .get_mut(HEADER_SIZE + 8..)?
            .get_mut(..report_size.checked_mul(count)?)?;
        let device = self
            .devices
            .entry(header.hDevice.0 as isize)
            .or_insert_with(|| TouchpadDevice::new(header.hDevice))
            .as_mut()?;
        let mut steps = 0;
        let (mut dx, mut dy) = (0i32, 0i32);
        for report in reports.chunks_exact_mut(report_size) {
            let (report_steps, [report_dx, report_dy]) =
                device.read_report(report, over_taskbar, time, boost_level);
            steps += report_steps;
            dx = dx.saturating_add(report_dx);
            dy = dy.saturating_add(report_dy);
        }
        Some((steps, self.motion_source.from_hid([dx, dy], time)))
    }

    fn read_mouse_motion(
        &mut self,
        handle: HANDLE,
        mouse: &RAWMOUSE,
        time: u32,
        level: u8,
    ) -> [i32; 2] {
        if mouse.lLastX == 0 && mouse.lLastY == 0 {
            return [0; 2];
        }
        let touchpad_mice = self
            .touchpad_mice
            .get_or_insert_with(mouse::TouchpadMice::detect);
        if !touchpad_mice.is_touchpad_motion(handle, mouse) {
            return [0; 2];
        }
        self.motion_source.saw_mouse(time);
        self.mouse_boost
            .extra_movement(handle, [mouse.lLastX, mouse.lLastY], level)
    }
}

#[derive(Default)]
struct MotionSource {
    last_mouse: Option<u32>,
    pending_hid: Option<HidMovement>,
}

struct HidMovement {
    start: u32,
    last: u32,
    delta: [i32; 2],
}

impl MotionSource {
    fn saw_mouse(&mut self, time: u32) {
        self.last_mouse = Some(time);
        self.pending_hid = None;
    }

    fn from_hid(&mut self, delta: [i32; 2], time: u32) -> [i32; 2] {
        // Windows may send both reports for one motion. Prefer the movement it turns into mouse input.
        if delta == [0; 2]
            || self
                .last_mouse
                .is_some_and(|last| time.wrapping_sub(last) <= MOUSE_MOTION_WINDOW_MS)
        {
            return [0; 2];
        }
        let pending = self.pending_hid.get_or_insert(HidMovement {
            start: time,
            last: time,
            delta: [0; 2],
        });
        if time.wrapping_sub(pending.last) > CONTACT_TIMEOUT_MS {
            *pending = HidMovement {
                start: time,
                last: time,
                delta: [0; 2],
            };
        }
        pending.last = time;
        for (total, movement) in pending.delta.iter_mut().zip(delta) {
            *total = total.saturating_add(movement);
        }
        if time.wrapping_sub(pending.start) >= HID_FALLBACK_DELAY_MS {
            std::mem::take(&mut pending.delta)
        } else {
            [0; 2]
        }
    }
}

impl Drop for TouchpadInput {
    fn drop(&mut self) {
        let devices = raw_input_devices(HWND::default(), RIDEV_REMOVE);
        unsafe {
            let _ = RegisterRawInputDevices(&devices, size_of::<RAWINPUTDEVICE>() as u32);
            let _ = DestroyWindow(self.window);
        }
    }
}

#[derive(Default)]
struct MouseBoost {
    source: Option<(isize, u8)>,
    remainder: [f64; 2],
}

impl MouseBoost {
    fn extra_movement(&mut self, handle: HANDLE, delta: [i32; 2], level: u8) -> [i32; 2] {
        let source = (handle.0 as isize, level);
        if self.source.replace(source) != Some(source) {
            self.remainder = [0.0; 2];
        }
        scaled_movement(
            delta.map(f64::from),
            f64::from(level) / 2.0,
            &mut self.remainder,
        )
    }
}

#[derive(Default)]
struct CursorBoost {
    previous: Option<(Contact, u32, u8)>,
    remainder: [f64; 2],
}

impl CursorBoost {
    fn extra_movement(&mut self, contact: Option<Contact>, time: u32, level: u8) -> [i32; 2] {
        let Some(contact) = contact.filter(|_| level != 0) else {
            *self = Self::default();
            return [0; 2];
        };
        let previous = self.previous.replace((contact, time, level));
        let Some((previous, _, _)) = previous.filter(|(previous, last_time, last_level)| {
            previous.id == contact.id
                && time.wrapping_sub(*last_time) <= CONTACT_TIMEOUT_MS
                && *last_level == level
        }) else {
            self.remainder = [0.0; 2];
            return [0; 2];
        };

        // Contact coordinates use the touchpad height as the common unit for both axes.
        let scale = f64::from(level) * BOOST_PIXELS_PER_PAD_HEIGHT;
        let delta = [contact.x - previous.x, contact.y - previous.y];
        scaled_movement(delta, scale, &mut self.remainder)
    }
}

fn scaled_movement(delta: [f64; 2], scale: f64, remainder: &mut [f64; 2]) -> [i32; 2] {
    std::array::from_fn(|axis| {
        let pixels = delta[axis] * scale + remainder[axis];
        let whole = pixels as i32;
        remainder[axis] = pixels.fract();
        whole
    })
}

struct TouchpadDevice {
    descriptor: Vec<usize>,
    count_collection: u16,
    fingers: Vec<Finger>,
    gesture: Swipe,
    cursor_boost: CursorBoost,
}

struct Finger {
    collection: u16,
    report_id: u8,
    x: HIDP_VALUE_CAPS,
    y: HIDP_VALUE_CAPS,
}

impl TouchpadDevice {
    fn new(handle: HANDLE) -> Option<Self> {
        let mut bytes = 0;
        unsafe { GetRawInputDeviceInfoW(Some(handle), RIDI_PREPARSEDDATA, None, &mut bytes) };
        if bytes == 0 || bytes == u32::MAX {
            return None;
        }
        let mut descriptor = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        let data = descriptor.as_mut_ptr();
        let written = unsafe {
            GetRawInputDeviceInfoW(
                Some(handle),
                RIDI_PREPARSEDDATA,
                Some(data.cast()),
                &mut bytes,
            )
        };
        if written == 0 || written == u32::MAX {
            return None;
        }
        let preparsed = PHIDP_PREPARSED_DATA(data as isize);
        let mut caps = HIDP_CAPS::default();
        if unsafe { HidP_GetCaps(preparsed, &mut caps) } != HIDP_STATUS_SUCCESS {
            return None;
        }
        let mut count = caps.NumberInputValueCaps;
        let mut values = vec![HIDP_VALUE_CAPS::default(); usize::from(count)];
        if unsafe { HidP_GetValueCaps(HidP_Input, values.as_mut_ptr(), &mut count, preparsed) }
            != HIDP_STATUS_SUCCESS
        {
            return None;
        }
        values.truncate(usize::from(count));
        let count_collection = values
            .iter()
            .find(|caps| has_usage(caps, HID_USAGE_PAGE_DIGITIZER, CONTACT_COUNT))?
            .LinkCollection;
        let mut fingers: Vec<_> = values
            .iter()
            .filter(|caps| has_usage(caps, HID_USAGE_PAGE_GENERIC, HID_USAGE_GENERIC_Y))
            .filter_map(|y| {
                let x = values.iter().find(|x| {
                    x.LinkCollection == y.LinkCollection
                        && x.ReportID == y.ReportID
                        && has_usage(x, HID_USAGE_PAGE_GENERIC, HID_USAGE_GENERIC_X)
                })?;
                Some(Finger {
                    collection: y.LinkCollection,
                    report_id: y.ReportID,
                    x: *x,
                    y: *y,
                })
            })
            .collect();
        fingers.sort_unstable_by_key(|finger| (finger.report_id, finger.collection));
        fingers.dedup_by_key(|finger| (finger.report_id, finger.collection));
        if fingers.is_empty() {
            return None;
        }
        Some(Self {
            descriptor,
            count_collection,
            fingers,
            gesture: Swipe::default(),
            cursor_boost: CursorBoost::default(),
        })
    }

    fn read_report(
        &mut self,
        report: &mut [u8],
        over_taskbar: bool,
        time: u32,
        boost_level: u8,
    ) -> (i32, [i32; 2]) {
        let descriptor = PHIDP_PREPARSED_DATA(self.descriptor.as_ptr() as isize);
        let Some(count) = usage_value(
            descriptor,
            report,
            self.count_collection,
            HID_USAGE_PAGE_DIGITIZER,
            CONTACT_COUNT,
        ) else {
            return (0, [0; 2]);
        };
        let report_id = report[0];
        let mut slots = self
            .fingers
            .iter()
            .filter(|finger| finger.report_id == report_id);
        let contact = if boost_level != 0 && count == 1 {
            slots.find_map(|finger| finger.contact(descriptor, report))
        } else {
            None
        };
        let movement = self.cursor_boost.extra_movement(contact, time, boost_level);
        if !over_taskbar {
            return (0, movement);
        }
        let steps = if count == 2 || (count == 0 && self.gesture.pending.is_some()) {
            let first = slots.next();
            let second = slots.next();
            let contacts = [first, second]
                .map(|slot| slot.and_then(|finger| finger.contact(descriptor, report)));
            self.gesture.report(count, contacts, second.is_none())
        } else {
            self.gesture = Swipe::default();
            0
        };
        (steps, movement)
    }
}

fn has_usage(caps: &HIDP_VALUE_CAPS, page: u16, usage: u16) -> bool {
    caps.UsagePage == page
        && unsafe {
            if caps.IsRange {
                (caps.Anonymous.Range.UsageMin..=caps.Anonymous.Range.UsageMax).contains(&usage)
            } else {
                caps.Anonymous.NotRange.Usage == usage
            }
        }
}

fn usage_value(
    descriptor: PHIDP_PREPARSED_DATA,
    report: &[u8],
    collection: u16,
    page: u16,
    usage: u16,
) -> Option<u32> {
    let mut value = 0;
    let status = unsafe {
        HidP_GetUsageValue(
            HidP_Input,
            page,
            Some(collection),
            usage,
            &mut value,
            descriptor,
            report,
        )
    };
    (status == HIDP_STATUS_SUCCESS).then_some(value)
}

impl Finger {
    fn is_confident_contact(&self, descriptor: PHIDP_PREPARSED_DATA, report: &mut [u8]) -> bool {
        let mut buttons = [0; 16];
        let mut count = buttons.len() as u32;
        let status = unsafe {
            HidP_GetUsages(
                HidP_Input,
                HID_USAGE_PAGE_DIGITIZER,
                Some(self.collection),
                buttons.as_mut_ptr(),
                &mut count,
                descriptor,
                report,
            )
        };
        status == HIDP_STATUS_SUCCESS
            && buttons.get(..count as usize).is_some_and(|buttons| {
                buttons.contains(&HID_USAGE_DIGITIZER_TIP_SWITCH) && buttons.contains(&CONFIDENCE)
            })
    }

    fn contact(&self, descriptor: PHIDP_PREPARSED_DATA, report: &mut [u8]) -> Option<Contact> {
        if !self.is_confident_contact(descriptor, report) {
            return None;
        }
        let id = usage_value(
            descriptor,
            report,
            self.collection,
            HID_USAGE_PAGE_DIGITIZER,
            CONTACT_ID,
        )?;
        let x = usage_value(
            descriptor,
            report,
            self.collection,
            HID_USAGE_PAGE_GENERIC,
            HID_USAGE_GENERIC_X,
        )?;
        let y = usage_value(
            descriptor,
            report,
            self.collection,
            HID_USAGE_PAGE_GENERIC,
            HID_USAGE_GENERIC_Y,
        )?;
        let width = f64::from(self.x.PhysicalMax) - f64::from(self.x.PhysicalMin);
        let height = f64::from(self.y.PhysicalMax) - f64::from(self.y.PhysicalMin);
        let aspect = if width > 0.0
            && height > 0.0
            && self.x.Units == self.y.Units
            && self.x.UnitsExp == self.y.UnitsExp
        {
            width / height
        } else {
            1.0
        };
        Some(Contact {
            id,
            x: normalize(x, &self.x)? * aspect,
            y: normalize(y, &self.y)?,
        })
    }
}

fn normalize(value: u32, caps: &HIDP_VALUE_CAPS) -> Option<f64> {
    let min = f64::from(caps.LogicalMin);
    let range = f64::from(caps.LogicalMax) - min;
    (range > 0.0).then(|| ((f64::from(value) - min) / range).clamp(0.0, 1.0))
}

#[derive(Clone, Copy)]
struct Contact {
    id: u32,
    x: f64,
    y: f64,
}

#[derive(Default)]
struct Swipe {
    pending: Option<Contact>,
    anchor: Option<[Contact; 2]>,
}

impl Swipe {
    fn report(&mut self, count: u32, contacts: [Option<Contact>; 2], single_slot: bool) -> i32 {
        let previous = self.pending.take();
        let pair = match (count, contacts) {
            // A hybrid device with one slot sends the second contact in a zero-count report.
            (2, [Some(first), None]) if single_slot => {
                self.pending = Some(first);
                return 0;
            }
            (0, [Some(second), _]) => previous.map(|first| [first, second]),
            (2, [Some(first), Some(second)]) => Some([first, second]),
            _ => None,
        };
        self.track(pair)
    }

    fn track(&mut self, pair: Option<[Contact; 2]>) -> i32 {
        let Some(mut pair) = pair.filter(|[a, b]| a.id != b.id) else {
            self.anchor = None;
            return 0;
        };
        pair.sort_unstable_by_key(|contact| contact.id);
        let anchor = self.anchor.get_or_insert(pair);
        if anchor[0].id != pair[0].id || anchor[1].id != pair[1].id {
            *anchor = pair;
            return 0;
        }

        // Count only vertical travel shared by both fingers. A pinch moves them apart or together.
        let a = anchor[0].y - pair[0].y;
        let b = anchor[1].y - pair[1].y;
        let vertical = if a.signum() == b.signum() {
            a.abs().min(b.abs()).copysign(a)
        } else {
            0.0
        };
        let horizontal = ((pair[0].x - anchor[0].x) + (pair[1].x - anchor[1].x)).abs() / 2.0;
        if horizontal >= STEP_DISTANCE && horizontal >= vertical.abs() {
            *anchor = pair;
            return 0;
        }
        let steps = (vertical / STEP_DISTANCE) as i32;
        if steps != 0 {
            let consumed = f64::from(steps) * STEP_DISTANCE;
            for (start, current) in anchor.iter_mut().zip(pair) {
                start.x = current.x;
                start.y -= consumed;
            }
        }
        steps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_a_background_input_window() {
        let _input = TouchpadInput::new().expect("register background touchpad input");
    }

    #[test]
    fn the_same_touchpad_stroke_travels_farther_at_higher_boost_levels() {
        for level in 0..=MAX_CURSOR_BOOST {
            let mut boost = CursorBoost::default();
            assert_eq!(
                boost.extra_movement(Some(contact(1, 0.25, 0.5)), 10, level),
                [0, 0]
            );
            let expected = i32::from(level) * 50;
            assert_eq!(
                boost.extra_movement(Some(contact(1, 0.375, 0.375)), 20, level),
                [expected, -expected]
            );
        }
    }

    #[test]
    fn cursor_boost_carries_fractional_movement() {
        let mut boost = CursorBoost::default();
        for packet in 0..=3 {
            let distance = f64::from(packet) / 1024.0;
            let expected = i32::from(packet == 3);
            let sample = contact(1, 0.5 + distance, 0.5 - distance);
            assert_eq!(
                boost.extra_movement(Some(sample), packet * 10, 1),
                [expected, -expected]
            );
        }
    }

    #[test]
    fn the_same_mouse_format_motion_grows_at_each_touchpad_boost_level() {
        let mut boost = MouseBoost::default();
        for level in 0..=MAX_CURSOR_BOOST {
            let expected = i32::from(level) * 6;
            assert_eq!(
                boost.extra_movement(HANDLE::default(), [12, -12], level),
                [expected, -expected],
            );
        }
    }

    #[test]
    fn prefers_native_mouse_motion_without_counting_the_same_hid_motion() {
        let mut source = MotionSource::default();
        assert_eq!(source.from_hid([5, -2], 10), [0, 0]);
        source.saw_mouse(20);
        assert_eq!(source.from_hid([5, -2], 50), [0, 0]);
        assert_eq!(source.from_hid([3, -1], 110), [0, 0]);
        assert_eq!(source.from_hid([4, -2], 142), [7, -3]);
    }

    #[test]
    fn cursor_boost_restarts_after_contact_level_or_timing_changes() {
        let mut boost = CursorBoost::default();
        let initial = Some(contact(1, 0.25, 0.5));
        let next = Some(contact(1, 0.375, 0.375));
        assert_eq!(boost.extra_movement(initial, 10, 3), [0, 0]);
        assert_eq!(boost.extra_movement(None, 20, 3), [0, 0]);
        assert_eq!(boost.extra_movement(next, 30, 3), [0, 0]);
        assert_eq!(boost.extra_movement(initial, 40, 1), [0, 0]);
        assert_eq!(boost.extra_movement(next, 200, 1), [0, 0]);
        assert_eq!(
            boost.extra_movement(Some(contact(2, 0.25, 0.5)), 210, 1),
            [0, 0]
        );
    }

    fn contact(id: u32, x: f64, y: f64) -> Contact {
        Contact { id, x, y }
    }

    fn pair(x: f64, y: f64) -> [Option<Contact>; 2] {
        [Some(contact(1, x, y)), Some(contact(2, x + 0.2, y))]
    }

    #[test]
    fn vertical_swipes_accumulate_motion_in_both_directions() {
        let mut swipe = Swipe::default();
        assert_eq!(swipe.report(2, pair(0.2, 0.75), false), 0);
        assert_eq!(swipe.report(2, pair(0.2, 0.72), false), 0);
        assert_eq!(swipe.report(2, pair(0.2, 0.63), false), 2);
        assert_eq!(swipe.report(2, pair(0.2, 0.59), false), 1);
        assert_eq!(swipe.report(2, pair(0.2, 0.66), false), -1);
    }

    #[test]
    fn hybrid_reports_wait_for_both_contacts_and_allow_reversed_slot_order() {
        let mut swipe = Swipe::default();
        let [first, second] = pair(0.2, 0.5);
        assert_eq!(swipe.report(2, [first, None], true), 0);
        assert_eq!(swipe.report(0, [second, None], true), 0);
        let [first, second] = pair(0.2, 0.42);
        assert_eq!(swipe.report(2, [second, None], true), 0);
        assert_eq!(swipe.report(0, [first, None], true), 1);
    }

    #[test]
    fn ignores_horizontal_swipes_pinches_and_incomplete_pairs() {
        let mut swipe = Swipe::default();
        assert_eq!(swipe.report(2, pair(0.2, 0.5), false), 0);
        assert_eq!(swipe.report(2, pair(0.4, 0.53), false), 0);
        let pinch = [Some(contact(1, 0.4, 0.4)), Some(contact(2, 0.6, 0.66))];
        assert_eq!(swipe.report(2, pinch, false), 0);
        assert_eq!(swipe.report(2, [pinch[0], None], false), 0);
        assert_eq!(swipe.report(2, pair(0.4, 0.25), false), 0);
    }

    #[test]
    fn changing_contact_ids_restarts_the_swipe() {
        let mut swipe = Swipe::default();
        assert_eq!(swipe.report(2, pair(0.2, 0.5), false), 0);
        let replacement = [Some(contact(1, 0.2, 0.3)), Some(contact(3, 0.4, 0.3))];
        assert_eq!(swipe.report(2, replacement, false), 0);
    }
}
