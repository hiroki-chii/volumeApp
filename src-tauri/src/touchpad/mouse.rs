use std::{collections::HashSet, mem::size_of};

use windows::{
    core::PCWSTR,
    Win32::{
        Devices::{
            DeviceAndDriverInstallation::{
                CM_Get_Device_Interface_PropertyW, CM_Get_Parent, CM_Locate_DevNodeW,
                CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL, CR_SUCCESS,
            },
            HumanInterfaceDevice::{HID_USAGE_DIGITIZER_TOUCH_PAD, HID_USAGE_PAGE_DIGITIZER},
            Properties::{DEVPKEY_Device_InstanceId, DEVPROP_TYPE_STRING},
        },
        Foundation::HANDLE,
        UI::Input::{
            GetRawInputDeviceInfoW, GetRawInputDeviceList,
            KeyboardAndMouse::{
                SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
            },
            MOUSE_MOVE_ABSOLUTE, RAWINPUTDEVICELIST, RAWMOUSE, RIDI_DEVICEINFO, RIDI_DEVICENAME,
            RID_DEVICE_INFO, RIM_TYPEHID, RIM_TYPEMOUSE,
        },
    },
};

const BOOST_INPUT_TAG: u32 = 0x5641_5450;

pub(super) fn move_pointer_relative(movement: [i32; 2]) {
    if movement == [0; 2] {
        return;
    }
    // Queue the extra movement in the same stream as ordinary input to preserve their ordering.
    let input = relative_motion_input(movement);
    unsafe { SendInput(&[input], size_of::<INPUT>() as i32) };
}

fn relative_motion_input([dx, dy]: [i32; 2]) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                dwFlags: MOUSEEVENTF_MOVE,
                dwExtraInfo: BOOST_INPUT_TAG as usize,
                ..Default::default()
            },
        },
    }
}

#[derive(Default)]
pub(super) struct TouchpadMice {
    has_touchpad: bool,
    mouse_handles: HashSet<isize>,
}

impl TouchpadMice {
    pub(super) fn detect() -> Self {
        let devices = raw_devices();
        let mut touchpads = devices
            .iter()
            .filter(|device| device.dwType == RIM_TYPEHID && is_touchpad(device.hDevice))
            .peekable();
        let has_touchpad = touchpads.peek().is_some();
        let parents: HashSet<_> = touchpads
            .filter_map(|device| device_parent(device.hDevice))
            .collect();
        let mouse_handles = devices
            .iter()
            .filter(|device| device.dwType == RIM_TYPEMOUSE)
            .filter(|device| {
                device_parent(device.hDevice).is_some_and(|parent| parents.contains(&parent))
            })
            .map(|device| device.hDevice.0 as isize)
            .collect();
        Self {
            has_touchpad,
            mouse_handles,
        }
    }

    pub(super) fn is_touchpad_motion(&self, handle: HANDLE, mouse: &RAWMOUSE) -> bool {
        // Touch and pen can also lack a device handle. Ignore absolute or pointer-promoted input.
        let touch_or_pen = mouse.ulExtraInformation & 0xffff_ff00 == 0xff51_5700;
        mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 == 0
            && !touch_or_pen
            && mouse.ulExtraInformation != BOOST_INPUT_TAG
            && if handle.0.is_null() {
                self.has_touchpad
            } else {
                self.mouse_handles.contains(&(handle.0 as isize))
            }
    }
}

fn raw_devices() -> Vec<RAWINPUTDEVICELIST> {
    let entry_size = size_of::<RAWINPUTDEVICELIST>() as u32;
    let mut count = 0;
    if unsafe { GetRawInputDeviceList(None, &mut count, entry_size) } != 0 || count == 0 {
        return Vec::new();
    }
    let mut devices = vec![RAWINPUTDEVICELIST::default(); count as usize];
    let written =
        unsafe { GetRawInputDeviceList(Some(devices.as_mut_ptr()), &mut count, entry_size) };
    if written == u32::MAX {
        return Vec::new();
    }
    devices.truncate(written as usize);
    devices
}

fn is_touchpad(handle: HANDLE) -> bool {
    let mut size = size_of::<RID_DEVICE_INFO>() as u32;
    let mut info = RID_DEVICE_INFO {
        cbSize: size,
        ..Default::default()
    };
    let result = unsafe {
        GetRawInputDeviceInfoW(
            Some(handle),
            RIDI_DEVICEINFO,
            Some((&mut info as *mut RID_DEVICE_INFO).cast()),
            &mut size,
        )
    };
    if result == u32::MAX || info.dwType != RIM_TYPEHID {
        return false;
    }
    let hid = unsafe { info.Anonymous.hid };
    hid.usUsagePage == HID_USAGE_PAGE_DIGITIZER && hid.usUsage == HID_USAGE_DIGITIZER_TOUCH_PAD
}

fn device_parent(handle: HANDLE) -> Option<u32> {
    let mut name_len = 0;
    unsafe { GetRawInputDeviceInfoW(Some(handle), RIDI_DEVICENAME, None, &mut name_len) };
    if name_len == 0 {
        return None;
    }
    let mut name = vec![0u16; name_len as usize + 1];
    if unsafe {
        GetRawInputDeviceInfoW(
            Some(handle),
            RIDI_DEVICENAME,
            Some(name.as_mut_ptr().cast()),
            &mut name_len,
        )
    } == u32::MAX
    {
        return None;
    }

    let name = PCWSTR(name.as_ptr());
    let mut value_type = Default::default();
    let mut bytes = 0;
    let status = unsafe {
        CM_Get_Device_Interface_PropertyW(
            name,
            &DEVPKEY_Device_InstanceId,
            &mut value_type,
            None,
            &mut bytes,
            0,
        )
    };
    if status != CR_BUFFER_SMALL || bytes == 0 {
        return None;
    }
    let mut instance_id = vec![0u16; (bytes as usize).div_ceil(size_of::<u16>()) + 1];
    let status = unsafe {
        CM_Get_Device_Interface_PropertyW(
            name,
            &DEVPKEY_Device_InstanceId,
            &mut value_type,
            Some(instance_id.as_mut_ptr().cast()),
            &mut bytes,
            0,
        )
    };
    if status != CR_SUCCESS || value_type != DEVPROP_TYPE_STRING {
        return None;
    }
    let (mut node, mut parent) = (0, 0);
    if unsafe {
        CM_Locate_DevNodeW(
            &mut node,
            PCWSTR(instance_id.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        )
    } != CR_SUCCESS
    {
        return None;
    }
    (unsafe { CM_Get_Parent(&mut parent, node, 0) } == CR_SUCCESS).then_some(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_paired_and_promoted_touchpad_motion() {
        let devices = TouchpadMice {
            has_touchpad: true,
            mouse_handles: HashSet::from([1]),
        };
        let mut mouse = RAWMOUSE::default();
        assert!(devices.is_touchpad_motion(HANDLE(1usize as _), &mouse));
        assert!(devices.is_touchpad_motion(HANDLE::default(), &mouse));
        assert!(!devices.is_touchpad_motion(HANDLE(2usize as _), &mouse));
        mouse.usFlags = MOUSE_MOVE_ABSOLUTE;
        assert!(!devices.is_touchpad_motion(HANDLE::default(), &mouse));
        mouse.usFlags = Default::default();
        mouse.ulExtraInformation = 0xff51_5780;
        assert!(!devices.is_touchpad_motion(HANDLE::default(), &mouse));
    }

    #[test]
    fn boost_queues_relative_motion_and_does_not_reprocess_it() {
        let devices = TouchpadMice {
            has_touchpad: true,
            ..Default::default()
        };
        let input = relative_motion_input([24, -12]);
        assert_eq!(input.r#type, INPUT_MOUSE);
        let movement = unsafe { input.Anonymous.mi };
        assert_eq!(movement.dwFlags, MOUSEEVENTF_MOVE);
        assert_eq!([movement.dx, movement.dy], [24, -12]);
        let mouse = RAWMOUSE {
            lLastX: movement.dx,
            lLastY: movement.dy,
            ulExtraInformation: movement.dwExtraInfo as u32,
            ..Default::default()
        };
        assert!(!devices.is_touchpad_motion(HANDLE::default(), &mouse));
    }
}
