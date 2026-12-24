//! Memory that nobody may read stands in for the environment. Reading one variable goes
//! through `getenv`, which knows where they really are. Whoever goes through all of them
//! reads that memory, and `watch` sees it; also when all are handed to a new program. This is
//! only for a program that `watch` runs.
use super::{c_char, environ, note, value, TO};
use core::{
    ffi::{c_int, c_void},
    mem::transmute,
    ptr,
};

extern "C" {
    fn mmap(at: *mut c_void, len: usize, may: c_int, how: c_int, fd: c_int, from: i64) -> *mut c_void;
    fn mprotect(at: *mut c_void, len: usize, may: c_int) -> c_int;
    fn dlsym(from: *mut c_void, name: *const c_char) -> *mut c_void;
}
type Environment = *mut *mut c_char;
// As in `asked.rs`: an address that every processor has and no loader uses, and more than
// the largest page. After the trap is the address of `environ`, then the environment.
const TRAP: usize = 0x2a_0000_0000;
const STEP: usize = 0x1_0000;
const REAL: usize = TRAP + STEP + 8;
/// How many variables there can be.
const MANY: usize = 0x2_0000;
const WANTED: &[u8] = b"KIRI_TRAP";
/// Stands for no name: the trap is set.
const SET: &[u8] = b"=\0";

pub unsafe fn set() {
    let mut from = environ;
    let mut to = environ;
    let mut wanted = false;
    while !(*from).is_null() {
        if value(*from, WANTED).is_some() {
            wanted = true;
        } else {
            *to = *from;
            to = to.add(1);
        }
        from = from.add(1);
    }
    *to = ptr::null_mut();
    let len = STEP + (MANY + 2) * 8;
    // PROT_NONE; MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE
    if !wanted || mmap(TRAP as _, len, 0, 0x10_0022, -1, 0) as usize != TRAP {
        return;
    }
    if mprotect((TRAP + STEP) as _, len - STEP, 3) != 0 {
        return;
    }
    *((TRAP + STEP) as *mut *mut Environment) = &raw mut environ;
    if keep(environ) {
        environ = TRAP as _;
        note(TO, &SET[..1]);
    }
}
/// Copy it to its place behind the trap.
unsafe fn keep(from: Environment) -> bool {
    let to = REAL as Environment;
    for i in 0..MANY {
        *to.add(i) = *from.add(i);
        if (*from.add(i)).is_null() {
            return true;
        }
    }
    false
}
pub unsafe fn real(environment: Environment) -> Environment {
    match environment as usize {
        TRAP => REAL as _,
        _ => environment,
    }
}
/// The function of this name that the program would have without this library.
unsafe fn next(name: &[u8]) -> *mut c_void {
    dlsym(-1isize as _, name.as_ptr().cast()) // RTLD_NEXT
}
type Text = *const c_char;
/// rustc sets one for itself. The C library may put the environment in another place then.
#[no_mangle]
unsafe extern "C" fn setenv(name: Text, value: Text, over: c_int) -> c_int {
    let f: unsafe extern "C" fn(Text, Text, c_int) -> c_int = transmute(next(b"setenv\0"));
    let trapped = environ as usize == TRAP;
    if trapped {
        environ = REAL as _;
    }
    let done = f(name, value, over);
    if trapped && (environ as usize == REAL || keep(environ)) {
        environ = TRAP as _;
    }
    done
}
