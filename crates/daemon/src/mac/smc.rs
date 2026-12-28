//! The sensors in the processor's cores. Only the controller of the hardware (SMC) knows them.
//! Reading it needs no root. Apple does not document it: the layout and the names are those that
//! tools which show temperatures have in common.

use std::{ffi::c_char, sync::OnceLock};

/// What goes in and comes out of each call.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Message {
    key: u32,
    version: [u8; 6],
    _gap: u16,
    limits: [u32; 4],
    size: u32,
    kind: u32,
    attributes: u8,
    _gap2: [u8; 3],
    result: u8,
    status: u8,
    command: u8,
    _gap3: u8,
    index: u32,
    bytes: [u8; 32],
}

const _: () = assert!(size_of::<Message>() == 80);

const CALL: u32 = 2;
const READ: u8 = 5;
const NAME_AT: u8 = 8;
const DESCRIBE: u8 = 9;
const FLOAT: u32 = u32::from_be_bytes(*b"flt ");
/// Far more than there are, in case the answer is nonsense.
const MAX_KEYS: u32 = 20_000;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    static mach_task_self_: u32;
    fn IOServiceMatching(name: *const c_char) -> *mut std::ffi::c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut std::ffi::c_void) -> u32;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const Message,
        input_size: usize,
        output: *mut Message,
        output_size: *mut usize,
    ) -> i32;
}

struct Controller(u32);

impl Controller {
    fn open() -> Option<Self> {
        // SAFETY: the name ends with a zero, the lookup takes over the dictionary, and the
        // service is released once.
        unsafe {
            let matching = IOServiceMatching(c"AppleSMC".as_ptr());
            let service = IOServiceGetMatchingService(0, matching);
            if service == 0 {
                return None;
            }
            let mut connection = 0;
            let failed = IOServiceOpen(service, mach_task_self_, 0, &raw mut connection);
            IOObjectRelease(service);
            (failed == 0).then(|| Self(connection))
        }
    }

    fn call(&self, input: Message) -> Option<Message> {
        let mut output = Message::default();
        let mut size = size_of::<Message>();
        // SAFETY: both are as large as is said, and live until it returns.
        let failed = unsafe {
            IOConnectCallStructMethod(
                self.0,
                CALL,
                &raw const input,
                size,
                &raw mut output,
                &raw mut size,
            )
        };
        (failed == 0 && output.result == 0).then_some(output)
    }

    fn read(&self, key: u32, size: u32) -> Option<[u8; 4]> {
        let command = READ;
        let found = self.call(Message {
            key,
            size,
            command,
            ..Message::default()
        })?;
        found.bytes.first_chunk().copied()
    }

    /// The names of the sensors in the cores.
    fn find(&self) -> Vec<u32> {
        let count = self.read(u32::from_be_bytes(*b"#KEY"), 4);
        let count = count.map_or(0, u32::from_be_bytes).min(MAX_KEYS);
        let names = (0..count).filter_map(|index| {
            let command = NAME_AT;
            Some(
                self.call(Message {
                    index,
                    command,
                    ..Message::default()
                })?
                .key,
            )
        });
        let names = names.filter(|&key| is_core(key)).filter(|&key| {
            let command = DESCRIBE;
            self.call(Message {
                key,
                command,
                ..Message::default()
            })
            .is_some_and(|about| about.kind == FLOAT && about.size == 4)
        });
        let names: Vec<u32> = names.collect();
        // Those of the efficiency cores alone would say too little.
        let has_fast = names.iter().any(|key| key.to_be_bytes()[1] == b'p');
        if has_fast { names } else { Vec::new() }
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        // SAFETY: it was opened, and is closed once.
        unsafe { IOServiceClose(self.0) };
    }
}

/// `Tp..` are in the performance cores and `Te..` in the efficiency cores.
fn is_core(key: u32) -> bool {
    matches!(key.to_be_bytes(), [b'T', b'p' | b'e', ..])
}

/// The degrees of each. None where the controller has other names.
pub fn cores() -> Vec<f32> {
    // Looking through the thousands of names takes longer than all the rest.
    static NAMES: OnceLock<Vec<u32>> = OnceLock::new();
    let Some(controller) = Controller::open() else {
        return Vec::new();
    };
    let names = NAMES.get_or_init(|| controller.find());
    let read = names.iter().filter_map(|&key| controller.read(key, 4));
    read.map(f32::from_le_bytes).collect()
}

#[test]
fn names_of_cores() {
    let is_one = |name: &[u8; 4]| is_core(u32::from_be_bytes(*name));
    assert!(is_one(b"Tp0U") && is_one(b"Te04"));
    assert!(!is_one(b"TP0U") && !is_one(b"Tg0S") && !is_one(b"tp0U"));
}
