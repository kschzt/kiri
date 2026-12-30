//! Memory that nobody may read stands in for the environment. Reading one variable goes
//! through `getenv`, which knows where they really are. Whoever goes through all of them
//! reads that memory, and `watch` sees it. Handing them to a new program is not reading them.
//! This is only for a program that `watch` runs.
use super::{c_char, environ, note, value, TO};
use core::{
    ffi::{c_int, c_void},
    mem::transmute,
    ptr,
    sync::atomic::{AtomicU32, Ordering::SeqCst},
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
/// How many calls use the environment now.
static USERS: AtomicU32 = AtomicU32::new(0);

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
/// These read the environment by themselves, for PATH and for what they start.
unsafe fn during<T>(call: impl FnOnce() -> T) -> T {
    if environ as usize == TRAP {
        environ = REAL as _;
    }
    USERS.fetch_add(1, SeqCst);
    let done = call();
    if USERS.fetch_sub(1, SeqCst) == 1 && environ as usize == REAL {
        environ = TRAP as _;
    }
    done
}
type Text = *const c_char;
type Words = *const *mut c_char;
type Spawn = unsafe extern "C" fn(
    *mut c_int,
    Text,
    *const c_void,
    *const c_void,
    Words,
    Environment,
) -> c_int;
macro_rules! spawn {
    ($($name:ident $text:literal)*) => {$(
        #[no_mangle]
        unsafe extern "C" fn $name(
            pid: *mut c_int,
            program: Text,
            files: *const c_void,
            how: *const c_void,
            args: Words,
            all: Environment,
        ) -> c_int {
            let f: Spawn = transmute(next($text));
            during(|| f(pid, program, files, how, args, real(all)))
        }
    )*};
}
spawn!(posix_spawn b"posix_spawn\0" posix_spawnp b"posix_spawnp\0");
macro_rules! exec {
    ($($name:ident $text:literal)*) => {$(
        #[no_mangle]
        unsafe extern "C" fn $name(program: Text, args: Words) -> c_int {
            let f: unsafe extern "C" fn(Text, Words) -> c_int = transmute(next($text));
            during(|| f(program, args))
        }
    )*};
}
exec!(execv b"execv\0" execvp b"execvp\0");
macro_rules! execve {
    ($($name:ident $text:literal)*) => {$(
        #[no_mangle]
        unsafe extern "C" fn $name(program: Text, args: Words, all: Environment) -> c_int {
            let f: unsafe extern "C" fn(Text, Words, Environment) -> c_int =
                transmute(next($text));
            during(|| f(program, args, real(all)))
        }
    )*};
}
execve!(execve b"execve\0" execvpe b"execvpe\0");
/// The C library may put the changed environment in another place. rustc sets one for itself.
unsafe fn change(call: impl FnOnce() -> c_int) -> c_int {
    let trapped = environ as usize == TRAP;
    if trapped {
        environ = REAL as _;
    }
    let done = call();
    if trapped && (environ as usize == REAL || keep(environ)) {
        environ = TRAP as _;
    }
    done
}
#[no_mangle]
unsafe extern "C" fn setenv(name: Text, value: Text, over: c_int) -> c_int {
    let f: unsafe extern "C" fn(Text, Text, c_int) -> c_int = transmute(next(b"setenv\0"));
    change(|| f(name, value, over))
}
#[no_mangle]
unsafe extern "C" fn unsetenv(name: Text) -> c_int {
    let f: unsafe extern "C" fn(Text) -> c_int = transmute(next(b"unsetenv\0"));
    change(|| f(name))
}
#[no_mangle]
unsafe extern "C" fn putenv(entry: *mut c_char) -> c_int {
    let f: unsafe extern "C" fn(*mut c_char) -> c_int = transmute(next(b"putenv\0"));
    change(|| f(entry))
}
