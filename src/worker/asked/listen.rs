//! Loaded into a build script, this notes the name of every variable that the script
//! asks for. See `asked.rs`; `build.rs` compiles it, and once more with `trap`: then nobody
//! can read all variables at once without being noticed. With `every` it is for all programs
//! on a worker: the loader there finds it without a variable, and it says that it was loaded.
#![no_std]
#![cfg_attr(every, allow(dead_code))]
use core::{ffi::c_char, ptr};

extern "C" {
    static mut environ: *mut *mut c_char;
    fn open(path: *const c_char, flags: i32, ...) -> i32;
    fn write(fd: i32, from: *const u8, len: usize) -> isize;
    fn close(fd: i32) -> i32;
    #[cfg(every)]
    fn getpid() -> i32;
    fn __errno_location() -> *mut i32;
}
const APPEND: i32 = 0o1 | 0o2000 | 0o2000000; // O_WRONLY | O_APPEND | O_CLOEXEC
const PRELOAD: &[u8] = b"LD_PRELOAD";
const LIST: &[u8] = b"KIRI_ASKED";
/// Where to write. In the memory where the environment was at the start.
static mut TO: *const c_char = ptr::null();

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[cfg(trap)]
mod trap;
#[cfg(not(trap))]
mod trap {
    pub unsafe fn set() {}
    pub unsafe fn real(environment: *mut *mut super::c_char) -> *mut *mut super::c_char {
        environment
    }
}

/// Before the script's own code: take both variables out again, so that neither the
/// script nor anything that it starts sees them.
#[used]
#[link_section = ".init_array"]
static START: unsafe extern "C" fn(i32, *mut *mut c_char, *mut *mut c_char) = start;
#[cfg(every)]
unsafe extern "C" fn start(_: i32, _: *mut *mut c_char, _: *mut *mut c_char) {
    // As in `asked.rs`: `=`, and the number of the process.
    TO = c"/.kiri/heard".as_ptr();
    let mut text = [0u8; 12];
    // Without checks, as this library has nothing that a panic needs.
    let mut at = text.as_mut_ptr().add(text.len() - 1);
    let (end, mut rest) = (at, getpid() as u32);
    while rest > 0 {
        at = at.sub(1);
        *at = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    at = at.sub(1);
    *at = b'=';
    note(TO, core::slice::from_raw_parts(at, end.offset_from(at) as usize));
}
#[cfg(not(every))]
unsafe extern "C" fn start(_: i32, _: *mut *mut c_char, given: *mut *mut c_char) {
    // glibc hands over the environment, and may not have set its own variable yet.
    // musl has set that, and hands over nothing.
    let early = environ.is_null();
    let mut from = if early { given } else { environ };
    let mut to = from;
    while !(*from).is_null() {
        let entry = *from;
        let mut keep = entry;
        if let Some(value) = value(entry, LIST) {
            TO = value;
            keep = ptr::null_mut();
        } else if let Some(value) = value(entry, PRELOAD) {
            keep = rest(entry, value);
        }
        if !keep.is_null() {
            *to = keep;
            to = to.add(1);
        }
        from = from.add(1);
    }
    *to = ptr::null_mut();
    if !early {
        trap::set();
    }
}
/// The entry without this library, which is the first in the list; null if it was the
/// only one.
unsafe fn rest(entry: *mut c_char, value: *mut c_char) -> *mut c_char {
    let mut from = value;
    while *from != b':' as c_char {
        if *from == 0 {
            return ptr::null_mut();
        }
        from = from.add(1);
    }
    let mut to = value;
    loop {
        from = from.add(1);
        *to = *from;
        if *from == 0 {
            return entry;
        }
        to = to.add(1);
    }
}
/// The value in `entry` if it is `name=value`.
unsafe fn value(entry: *mut c_char, name: &[u8]) -> Option<*mut c_char> {
    let mut at = entry;
    for b in name {
        if *at != *b as c_char {
            return None;
        }
        at = at.add(1);
    }
    (*at == b'=' as c_char).then(|| at.add(1))
}

unsafe fn find(name: *const c_char) -> *mut c_char {
    let mut len = 0;
    while *name.add(len) != 0 {
        len += 1;
    }
    let name = core::slice::from_raw_parts(name.cast::<u8>(), len);
    let to = TO;
    if !to.is_null() {
        note(to, name);
    }
    let mut entry = trap::real(environ);
    while !name.is_empty() && !entry.is_null() && !(*entry).is_null() {
        if let Some(value) = value(*entry, name) {
            return value;
        }
        entry = entry.add(1);
    }
    ptr::null_mut()
}
/// With the zero at its end, in one piece: several threads may do this at once.
unsafe fn note(to: *const c_char, name: &[u8]) {
    let errno = *__errno_location();
    let fd = open(to, APPEND);
    if fd >= 0 {
        write(fd, name.as_ptr(), name.len() + 1);
        close(fd);
    }
    *__errno_location() = errno;
}
#[no_mangle]
unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    find(name)
}
#[no_mangle]
unsafe extern "C" fn secure_getenv(name: *const c_char) -> *mut c_char {
    find(name)
}
