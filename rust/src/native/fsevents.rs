//! FSEvents, loaded on first use: linking CoreServices would add over a millisecond to every start.

use std::ffi::{CStr, CString, OsStr, c_char, c_void};
use std::mem::transmute_copy;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use anyhow::{Result, anyhow, bail};

type Ref = *const c_void;
type Listener = Box<dyn Fn(PathBuf) + Send + Sync>;
type Callback = extern "C" fn(Ref, *const Listener, usize, *const *const c_char, *const u32, Ref);

const SINCE_NOW: u64 = u64::MAX;
const NO_DEFER: u32 = 0x02;
const FILE_EVENTS: u32 = 0x10;
/// Created, removed, renamed, or changed in content or attributes.
const CHANGES: u32 = 0xff00;

#[repr(C)]
struct Context {
    version: isize,
    info: *const Listener,
    retain: Ref,
    release: Ref,
    describe: Ref,
}

unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attributes: Ref) -> *mut c_void;
    fn dispatch_sync_f(queue: *mut c_void, context: Ref, work: extern "C" fn(Ref));
    fn dispatch_release(queue: *mut c_void);
}

macro_rules! api {
    ($($name:ident: $kind:ty,)*) => {
        #[allow(non_snake_case)]
        #[derive(Clone, Copy)]
        struct Api { $($name: $kind,)* }

        impl Api {
            fn load() -> Result<Self> {
                let library = c"/System/Library/Frameworks/CoreServices.framework/CoreServices";
                unsafe {
                    let library = libc::dlopen(library.as_ptr(), libc::RTLD_LAZY);
                    if library.is_null() {
                        bail!("Unable to load CoreServices.");
                    }
                    Ok(Self { $($name: {
                        let symbol = libc::dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast());
                        if symbol.is_null() {
                            bail!("CoreServices has no {}.", stringify!($name));
                        }
                        transmute_copy::<*mut c_void, $kind>(&symbol)
                    },)* })
                }
            }
        }
    };
}

api! {
    kCFTypeArrayCallBacks: Ref,
    CFStringCreateWithFileSystemRepresentation: extern "C" fn(Ref, *const c_char) -> Ref,
    CFArrayCreate: extern "C" fn(Ref, *const Ref, isize, Ref) -> Ref,
    CFRelease: extern "C" fn(Ref),
    FSEventStreamCreate: extern "C" fn(Ref, Callback, *const Context, Ref, u64, f64, u32) -> Ref,
    FSEventStreamSetDispatchQueue: extern "C" fn(Ref, *mut c_void),
    FSEventStreamStart: extern "C" fn(Ref) -> u8,
    FSEventStreamStop: extern "C" fn(Ref),
    FSEventStreamInvalidate: extern "C" fn(Ref),
    FSEventStreamRelease: extern "C" fn(Ref),
}

/// Cloning a file is reported for the original too.
fn is_change(flags: u32) -> bool {
    flags & CHANGES != 0
}

extern "C" fn deliver(
    _: Ref,
    listener: *const Listener,
    count: usize,
    paths: *const *const c_char,
    flags: *const u32,
    _: Ref,
) {
    for index in 0..count {
        if !is_change(unsafe { *flags.add(index) }) {
            continue;
        }
        let path = unsafe { CStr::from_ptr(*paths.add(index)) };
        unsafe { (*listener)(Path::new(OsStr::from_bytes(path.to_bytes())).into()) };
    }
}

extern "C" fn nothing(_: Ref) {}

/// Reports every change below some folders until it is dropped.
pub struct Stream {
    api: Api,
    stream: Ref,
    queue: *mut c_void,
    listener: *mut Listener,
}

unsafe impl Send for Stream {}

impl Stream {
    pub fn new(folders: &[PathBuf], changed: impl Fn(PathBuf) + Send + Sync + 'static) -> Result<Self> {
        let api = Api::load()?;
        let names = folders
            .iter()
            .map(|folder| CString::new(folder.as_os_str().as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let strings: Vec<Ref> = names
            .iter()
            .map(|name| (api.CFStringCreateWithFileSystemRepresentation)(null(), name.as_ptr()))
            .collect();
        if strings.iter().any(|s| s.is_null()) {
            bail!("Unable to watch {folders:?}.");
        }
        let array = (api.CFArrayCreate)(null(), strings.as_ptr(), strings.len() as isize, api.kCFTypeArrayCallBacks);
        strings.into_iter().for_each(|string| (api.CFRelease)(string));

        let listener: *mut Listener = Box::into_raw(Box::new(Box::new(changed)));
        let context = Context {
            version: 0,
            info: listener,
            retain: null(),
            release: null(),
            describe: null(),
        };
        let flags = NO_DEFER | FILE_EVENTS;
        let stream = (api.FSEventStreamCreate)(null(), deliver, &context, array, SINCE_NOW, 0.0, flags);
        (api.CFRelease)(array);
        let mut created = Self { api, stream, queue: null_mut(), listener };
        if stream.is_null() {
            return Err(anyhow!("Unable to watch {folders:?}."));
        }
        created.queue = unsafe { dispatch_queue_create(c"file-changes".as_ptr(), null()) };
        (api.FSEventStreamSetDispatchQueue)(stream, created.queue);
        if (api.FSEventStreamStart)(stream) == 0 {
            bail!("Unable to watch {folders:?}.");
        }
        Ok(created)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.stream.is_null() {
            (self.api.FSEventStreamStop)(self.stream);
            (self.api.FSEventStreamInvalidate)(self.stream);
            (self.api.FSEventStreamRelease)(self.stream);
        }
        unsafe {
            if !self.queue.is_null() {
                // Lets a delivery that is under way finish before its listener goes.
                dispatch_sync_f(self.queue, null(), nothing);
                dispatch_release(self.queue);
            }
            drop(Box::from_raw(self.listener));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn being_cloned_is_not_a_change() {
        const IS_FILE: u32 = 0x1_0000;
        const CLONED: u32 = 0x40_0000;
        const MODIFIED: u32 = 0x1000;
        assert!(!is_change(IS_FILE | CLONED));
        assert!(is_change(IS_FILE | CLONED | MODIFIED));
    }
}
