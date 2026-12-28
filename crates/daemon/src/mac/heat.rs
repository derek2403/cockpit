//! How hot the Mac is. Apple has no public way to ask, so this asks the sensors like the tools
//! that show it do. What it needs is looked up while running: a macOS without it costs the
//! number, and not the daemon.

#[cfg(target_os = "macos")]
#[path = "smc.rs"]
mod smc;

use protocol::Temperature;

/// Sensors that are not in use answer with thousands below zero.
#[cfg(any(target_os = "macos", test))]
fn is_plausible(degrees: f64) -> bool {
    degrees > 0.0 && degrees < 150.0
}

/// The average and the hottest of the cores.
#[cfg(any(target_os = "macos", test))]
fn cores(readings: &[f32]) -> Option<(f32, f32)> {
    let readings = readings.iter().copied();
    let good: Vec<f32> = readings.filter(|&at| is_plausible(at.into())).collect();
    let hottest = good.iter().copied().reduce(f32::max)?;
    Some((good.iter().sum::<f32>() / good.len() as f32, hottest))
}

/// The hottest of each kind. The sensors that are called dies here are only near the cores:
/// under load they are tens of degrees behind, so they are used only without `cores`.
#[cfg(any(target_os = "macos", test))]
fn summary(readings: &[(String, f64)], cores: Option<(f32, f32)>) -> Option<Temperature> {
    let hottest = |is_one: fn(&str) -> bool| {
        let all = readings.iter().filter(|(name, _)| is_one(name));
        let all = all.map(|(_, degrees)| *degrees);
        let hottest = all
            .filter(|&degrees| is_plausible(degrees))
            .reduce(f64::max);
        hottest.map(|degrees| degrees as f32)
    };
    let near = || hottest(|name| name.starts_with("PMU tdie") || name.contains(" MTR Temp"));
    Some(Temperature {
        chip: cores.map(|(average, _)| average).or_else(near)?,
        hottest: cores.map(|(_, hottest)| hottest),
        disk: hottest(|name| name.starts_with("NAND")),
        battery: hottest(|name| name.contains("battery")),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn read() -> Option<Temperature> {
    None
}

/// Blocks for a moment. One at a time, and none waits for long: sensors that hang must not
/// take one thread after another.
#[cfg(target_os = "macos")]
pub fn read() -> Option<Temperature> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let mut tries = 0;
    let _one = loop {
        match ONE.try_lock() {
            Ok(one) => break one,
            Err(_) if tries < 50 => tries += 1,
            Err(_) => return None,
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let cores = cores(&smc::cores());
    summary(&sensors::read().unwrap_or_default(), cores)
}

#[cfg(target_os = "macos")]
mod sensors {
    use std::{
        ffi::{CStr, c_char, c_void},
        ptr::null,
    };

    type Ref = *const c_void;

    const UTF8: u32 = 0x0800_0100;
    const INT: isize = 9;
    /// Apple's own page of sensors, and temperature on it.
    const PAGE: i32 = 0xff00;
    const USAGE: i32 = 5;
    const TEMPERATURE: i64 = 15;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFRelease(object: *mut c_void);
        fn CFStringCreateWithCString(allocator: Ref, text: *const c_char, encoding: u32) -> Ref;
        fn CFStringGetCString(text: Ref, to: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFStringGetTypeID() -> usize;
        fn CFGetTypeID(object: Ref) -> usize;
        fn CFNumberCreate(allocator: Ref, kind: isize, value: *const c_void) -> Ref;
        fn CFDictionaryCreate(
            allocator: Ref,
            keys: *const Ref,
            values: *const Ref,
            count: isize,
            key_calls: *const c_void,
            value_calls: *const c_void,
        ) -> Ref;
        fn CFArrayGetCount(array: Ref) -> isize;
        fn CFArrayGetValueAtIndex(array: Ref, at: isize) -> Ref;
    }

    /// Lets go of what it holds.
    struct Own(Ref);

    impl Own {
        fn new(object: Ref) -> Option<Self> {
            // Not `then_some`, which would make one for nothing, and macOS ends the process
            // that releases nothing.
            (!object.is_null()).then(|| Self(object))
        }

        fn text(text: &CStr) -> Option<Self> {
            // SAFETY: the text ends with a zero and is copied.
            Self::new(unsafe { CFStringCreateWithCString(null(), text.as_ptr(), UTF8) })
        }

        fn number(value: i32) -> Option<Self> {
            // SAFETY: `INT` stands for a C int, which is copied.
            Self::new(unsafe { CFNumberCreate(null(), INT, (&raw const value).cast()) })
        }
    }

    impl Drop for Own {
        fn drop(&mut self) {
            // SAFETY: it came from a function that hands over what it returns.
            unsafe { CFRelease(self.0.cast_mut()) }
        }
    }

    struct Calls {
        create: unsafe extern "C" fn(Ref) -> Ref,
        set_matching: unsafe extern "C" fn(Ref, Ref) -> i32,
        services: unsafe extern "C" fn(Ref) -> Ref,
        property: unsafe extern "C" fn(Ref, Ref) -> Ref,
        event: unsafe extern "C" fn(Ref, i64, i32, i64) -> Ref,
        value: unsafe extern "C" fn(Ref, i32) -> f64,
    }

    impl Calls {
        fn find() -> Option<Self> {
            let path = c"/System/Library/Frameworks/IOKit.framework/IOKit";
            // SAFETY: a library of the system, which stays loaded.
            let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY) };
            if library.is_null() {
                return None;
            }
            let find = |name: &CStr| {
                // SAFETY: `library` is open, and the name ends with a zero.
                let found = unsafe { libc::dlsym(library, name.as_ptr()) };
                (!found.is_null()).then_some(found)
            };
            // SAFETY: these are their signatures, as in Apple's published IOHIDFamily.
            unsafe {
                use std::mem::transmute as as_call;
                Some(Self {
                    create: as_call::<*mut c_void, unsafe extern "C" fn(Ref) -> Ref>(find(
                        c"IOHIDEventSystemClientCreate",
                    )?),
                    set_matching: as_call::<*mut c_void, unsafe extern "C" fn(Ref, Ref) -> i32>(
                        find(c"IOHIDEventSystemClientSetMatching")?,
                    ),
                    services: as_call::<*mut c_void, unsafe extern "C" fn(Ref) -> Ref>(find(
                        c"IOHIDEventSystemClientCopyServices",
                    )?),
                    property: as_call::<*mut c_void, unsafe extern "C" fn(Ref, Ref) -> Ref>(find(
                        c"IOHIDServiceClientCopyProperty",
                    )?),
                    event: as_call::<*mut c_void, unsafe extern "C" fn(Ref, i64, i32, i64) -> Ref>(
                        find(c"IOHIDServiceClientCopyEvent")?,
                    ),
                    value: as_call::<*mut c_void, unsafe extern "C" fn(Ref, i32) -> f64>(find(
                        c"IOHIDEventGetFloatValue",
                    )?),
                })
            }
        }
    }

    fn words(text: &Own) -> Option<String> {
        let mut buffer = [0_u8; 128];
        // SAFETY: only a string is read as one, and at most as much as there is room for.
        let done = unsafe {
            CFGetTypeID(text.0) == CFStringGetTypeID()
                && CFStringGetCString(text.0, buffer.as_mut_ptr().cast(), 128, UTF8) != 0
        };
        let words = CStr::from_bytes_until_nul(&buffer).ok()?;
        done.then(|| words.to_string_lossy().into_owned())
    }

    #[test]
    fn nothing_is_not_released() {
        assert!(Own::new(null()).is_none());
    }

    /// The names and degrees of all sensors.
    pub fn read() -> Option<Vec<(String, f64)>> {
        let calls = Calls::find()?;
        let keys = [Own::text(c"PrimaryUsagePage")?, Own::text(c"PrimaryUsage")?];
        let values = [Own::number(PAGE)?, Own::number(USAGE)?];
        let product = Own::text(c"Product")?;
        // SAFETY: two keys and two values, which the dictionary retains.
        let wanted = Own::new(unsafe {
            CFDictionaryCreate(
                null(),
                [keys[0].0, keys[1].0].as_ptr(),
                [values[0].0, values[1].0].as_ptr(),
                2,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        })?;
        // SAFETY: each call gets what the one before has returned, which `Own` keeps alive. The
        // services belong to their array.
        unsafe {
            let client = Own::new((calls.create)(null()))?;
            (calls.set_matching)(client.0, wanted.0);
            let services = Own::new((calls.services)(client.0))?;
            let services = (0..CFArrayGetCount(services.0)).filter_map(|at| {
                let service = CFArrayGetValueAtIndex(services.0, at);
                let name = words(&Own::new((calls.property)(service, product.0))?)?;
                let event = Own::new((calls.event)(service, TEMPERATURE, 0, 0))?;
                let degrees = (calls.value)(event.0, (TEMPERATURE as i32) << 16);
                Some((name, degrees))
            });
            Some(services.collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hottest_of_each_kind() {
        let of = |readings: &[(&str, f64)]| {
            let readings = readings.iter().map(|(name, at)| ((*name).to_owned(), *at));
            summary(&readings.collect::<Vec<_>>(), None)
        };
        let found = of(&[
            ("PMU tdie1", 61.5),
            ("PMU tdie2", 67.5),
            ("PMU tdev1", -9201.1),
            ("PMU tdie3", -9201.1),
            ("PMU tcal", 80.0),
            ("NAND CH0 temp", 47.0),
            ("gas gauge battery", 37.0),
        ]);
        let expected = Temperature {
            chip: 67.5,
            hottest: None,
            disk: Some(47.0),
            battery: Some(37.0),
        };
        assert_eq!(found, Some(expected));
        let older = of(&[("pACC MTR Temp Sensor2", 55.0)]).unwrap();
        assert_eq!((older.chip, older.disk), (55.0, None));
        assert_eq!(of(&[("NAND CH0 temp", 47.0)]), None);
    }

    #[test]
    fn the_cores_go_before_what_is_near_them() {
        let near = [("PMU tdie1".to_owned(), 60.0)];
        let found = summary(&near, cores(&[70.0, 0.0, 90.0, -5.0])).unwrap();
        assert_eq!((found.chip, found.hottest), (80.0, Some(90.0)));
        assert_eq!(cores(&[0.0]), None);
        assert!(summary(&[], Some((80.0, 90.0))).is_some());
    }

    /// Machines in the cloud have no sensors, but asking must do no harm.
    #[test]
    fn sensors_can_be_asked_again_and_again() {
        for _ in 0..3 {
            if let Some(now) = read() {
                assert!(is_plausible(now.chip.into()), "{now:?}");
            }
        }
    }
}
