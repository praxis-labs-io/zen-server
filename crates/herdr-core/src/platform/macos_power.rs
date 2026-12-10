//! IOKit's idle sleep assertion and battery reading.

use crate::awake::Battery;
use std::ffi::{CStr, c_char, c_void};
use std::sync::Mutex;

type CfRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: CfRef, text: *const c_char, encoding: u32) -> CfRef;
    fn CFRelease(value: CfRef);
    fn CFEqual(a: CfRef, b: CfRef) -> u8;
    fn CFArrayGetCount(array: CfRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> CfRef;
    fn CFDictionaryGetValue(dict: CfRef, key: CfRef) -> CfRef;
    fn CFNumberGetValue(number: CfRef, kind: isize, value: *mut c_void) -> u8;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(kind: CfRef, level: u32, name: CfRef, id: *mut u32) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
    fn IOPSCopyPowerSourcesInfo() -> CfRef;
    fn IOPSCopyPowerSourcesList(info: CfRef) -> CfRef;
    fn IOPSGetPowerSourceDescription(info: CfRef, source: CfRef) -> CfRef;
    fn IOPSGetProvidingPowerSourceType(info: CfRef) -> CfRef;
}

const UTF8: u32 = 0x0800_0100;
const LEVEL_ON: u32 = 255;
const SINT32: isize = 3;

static HELD: Mutex<Option<u32>> = Mutex::new(None);

fn same(a: CfRef, b: CfRef) -> bool {
    !a.is_null() && !b.is_null() && unsafe { CFEqual(a, b) } != 0
}

struct Owned(CfRef);

impl Owned {
    fn string(text: &CStr) -> Owned {
        Owned(unsafe { CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), UTF8) })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) }
        }
    }
}

pub fn hold(on: bool) -> Result<(), String> {
    let mut held = HELD.lock().unwrap_or_else(|p| p.into_inner());
    match (on, *held) {
        (true, None) => {
            let kind = Owned::string(c"PreventUserIdleSystemSleep");
            let name = Owned::string(&std::ffi::CString::new(crate::brand::BUNDLE_NAME).unwrap_or_default());
            let mut id = 0;
            let result = unsafe { IOPMAssertionCreateWithName(kind.0, LEVEL_ON, name.0, &mut id) };
            if result != 0 {
                return Err(format!("the idle sleep assertion failed ({result:#x})"));
            }
            *held = Some(id);
        }
        (false, Some(id)) => {
            let result = unsafe { IOPMAssertionRelease(id) };
            if result != 0 {
                return Err(format!("releasing the idle sleep assertion failed ({result:#x})"));
            }
            *held = None;
        }
        _ => {}
    }
    Ok(())
}

/// The internal battery's charge, and whether it powers the Mac; none without one.
pub fn battery() -> Option<Battery> {
    unsafe {
        let info = IOPSCopyPowerSourcesInfo();
        if info.is_null() {
            return None;
        }
        let info = Owned(info);
        let list = IOPSCopyPowerSourcesList(info.0);
        if list.is_null() {
            return None;
        }
        let list = Owned(list);
        let on_battery = same(IOPSGetProvidingPowerSourceType(info.0), Owned::string(c"Battery Power").0);
        let (kind, internal) = (Owned::string(c"Type"), Owned::string(c"InternalBattery"));
        let (current, max) = (Owned::string(c"Current Capacity"), Owned::string(c"Max Capacity"));
        (0..CFArrayGetCount(list.0)).find_map(|i| {
            let source = IOPSGetPowerSourceDescription(info.0, CFArrayGetValueAtIndex(list.0, i));
            if source.is_null() || !same(CFDictionaryGetValue(source, kind.0), internal.0) {
                return None;
            }
            let number = |key: &Owned| {
                let value = CFDictionaryGetValue(source, key.0);
                let mut n: i32 = 0;
                (!value.is_null() && CFNumberGetValue(value, SINT32, (&mut n as *mut i32).cast()) != 0).then_some(n)
            };
            let (current, max) = (number(&current)?, number(&max).filter(|m| *m > 0)?);
            Some(Battery { percent: (current * 100 / max).clamp(0, 100) as u8, on_battery })
        })
    }
}
