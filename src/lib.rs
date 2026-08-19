use std::ffi::{CStr, c_char, c_uchar, c_void};
use std::io::Read;
use std::mem::MaybeUninit;
use std::ptr::null;
use std::slice;
use std::sync::{Mutex, MutexGuard, OnceLock};

use wl_clipboard_rs::copy::{self, Options};
use wl_clipboard_rs::paste::{self, ClipboardType, Seat, get_contents, get_mime_types};

use arboard::Clipboard;

pub static THE_CLIPBOARD: OnceLock<Option<Mutex<Clipboard>>> = OnceLock::new();

/// Deals with all the awkwardness of maintaining a single mutex'd arboard clipboard instance.
pub fn acquire_clipboard() -> Option<MutexGuard<'static, Clipboard>> {
    let res: &'static Option<Mutex<Clipboard>> =
        THE_CLIPBOARD.get_or_init(|| match Clipboard::new() {
            Err(err) => {
                eprintln!(
                    "resonite-clipboard-rs: Could not create arboard::Clipboard: {:?}",
                    err
                );
                None
            }
            Ok(clip) => Some(Mutex::new(clip)),
        });
    if let Some(res) = res {
        match res.try_lock() {
            Ok(res) => Some(res),
            Err(err) => {
                eprintln!(
                    "resonite-clipboard-rs: Lock failure grabbing clipboard: {:?}",
                    err
                );
                None
            }
        }
    } else {
        None
    }
}

// So here's the deal.
// wl-clipboard-rs has better control over MIME types and stuff.
// But arboard is more portable.
// So for *text* copy/paste, we ALWAYS use arboard.
// But for anything else, we ALWAYS use wl-clipboard-rs.
// It helps that arboard already uses wl-clipboard-rs, so we're not duplicating the dependency.
// What "would be nice" is to maybe vendor arboard or find another crate for Linux-only targets.
// Alternatively the clipboard module's data model could be changed to better match the reality of cross-platform clipboard support.

#[unsafe(no_mangle)]
pub extern "C" fn copy_auto(data: *const c_uchar, data_length: u32) {
    let data_array: Box<[u8]> =
        unsafe { slice::from_raw_parts(data, data_length.try_into().unwrap()) }.into();
    match Options::new().copy(
        wl_clipboard_rs::copy::Source::Bytes(data_array),
        copy::MimeType::Autodetect,
    ) {
        Ok(_) => eprintln!("resonite-clipboard-rs: copy success"),
        Err(err) => eprintln!(
            "resonite-clipboard-rs: copy failure (likely X11; arboard isn't flexible enough for copying arbitrary binary data) {:?}",
            err
        ),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn copy_text(data: *const c_char) {
    let data_cstr = unsafe { CStr::from_ptr(data) }.to_string_lossy();
    if let Some(mut clipboard) = acquire_clipboard() {
        if let Err(err) = clipboard.set_text(data_cstr) {
            eprintln!("resonite-clipboard-rs: copy failure {:?}", err);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn copy_with_type(
    data: *const c_uchar,
    data_length: u32,
    mime_type_raw: *const c_char,
) {
    let a = unsafe { slice::from_raw_parts(data, data_length.try_into().unwrap()) };
    let mime_type_cstr = unsafe { CStr::from_ptr(mime_type_raw) };
    let mime_type = match mime_type_cstr.to_str() {
        Ok(s) => copy::MimeType::Specific(s.to_string()),
        Err(_) => copy::MimeType::Autodetect,
    };
    match Options::new().copy(wl_clipboard_rs::copy::Source::Bytes(a.into()), mime_type) {
        Ok(_) => eprintln!("resonite-clipboard-rs: copy success"),
        Err(err) => eprintln!(
            "resonite-clipboard-rs: copy failure (likely X11; arboard isn't flexible enough for copying arbitrary binary data) {:?}",
            err
        ),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn available_mime_types(size: *mut u32) -> *const c_uchar {
    let mime_types = match get_mime_types(ClipboardType::Regular, Seat::Unspecified) {
        Ok(t) => t,
        Err(err) => {
            // Returning null here breaks pasting _completely._ This is VERY BAD (try installing Redprint without paste), so we fake it.
            eprintln!(
                "resonite-clipboard-rs: Wayland get mime types failure, YOLOing text/plain: {:?}",
                err
            );
            let mut hashset = std::collections::HashSet::new();
            // Renderite.Host wants this *specific* string.
            // It also looks for "text/uri-list" for files.
            // In theory, we should be interfacing with X11 to do this.
            // However, this is "good enough" unless you want to find another clipboard library.
            let mut handled = false;
            if let Some(mut clip) = acquire_clipboard() {
                if let Ok(clip) = clip.get_text() {
                    if clip.starts_with("file:///") {
                        hashset.insert("text/uri-list".to_string());
                        handled = true;
                    }
                }
            }
            if !handled {
                hashset.insert("text/plain;charset=utf-8".to_string());
            }
            hashset
        }
    };
    let concatenated = mime_types.into_iter().fold("".to_string(), |mut acc, t| {
        acc.push_str(&t);
        acc.push('\n');
        acc
    });
    unsafe { size.write(concatenated.len().try_into().unwrap()) }
    let allocated = unsafe { libc::malloc(concatenated.len()) };
    let allocated_slice = unsafe {
        std::slice::from_raw_parts_mut::<u8>(allocated.cast(), concatenated.as_bytes().len())
    };
    allocated_slice.copy_from_slice(concatenated.as_bytes());
    allocated.cast()
}

/// This is used to 'respond to' a paste request.
/// This function is guaranteed to init size in all codepaths.
pub fn paste_respond<'prove_init>(
    size: &'prove_init mut MaybeUninit<u32>,
    contents: Option<&[u8]>,
) -> (&'prove_init mut u32, *const c_uchar) {
    if let Some(contents) = contents {
        let allocated = unsafe { libc::malloc(contents.len()) };
        if allocated.is_null() {
            eprintln!("resonite-clipboard-rs: paste failure in libc::malloc");
        } else {
            unsafe { allocated.copy_from(contents.as_ptr() as *const c_void, contents.len()) };
            return (size.write(contents.len() as u32), allocated.cast());
        }
    }
    return (size.write(0), null());
}

/// Paste 'driver'. We try Wayland, then arboard.
fn paste_driver(mime_type: paste::MimeType) -> Option<Vec<u8>> {
    match get_contents(ClipboardType::Regular, Seat::Unspecified, mime_type) {
        Ok((mut p, _)) => {
            let mut contents = vec![];
            match p.read_to_end(&mut contents) {
                Ok(_) => {
                    return Some(contents);
                }
                Err(err) => {
                    eprintln!("resonite-clipboard-rs: WL paste read failure {:?}", err);
                }
            }
        }
        Err(err) => {
            eprintln!("resonite-clipboard-rs: WL paste failure {:?}", err);
        }
    }
    // Wayland failed, try arboard
    if let Some(mut arboard) = acquire_clipboard() {
        match arboard.get_text() {
            Ok(res) => {
                eprintln!("resonite-clipboard-rs: arboard paste: {}", res);
                return Some(res.into_bytes());
            }
            Err(err) => {
                eprintln!("resonite-clipboard-rs: arboard paste failure {:?}", err);
            }
        }
    }
    return None;
}

#[unsafe(no_mangle)]
pub extern "C" fn paste_with_type(
    mime_type_raw: *const c_char,
    size: &mut MaybeUninit<u32>,
) -> *const c_uchar {
    let mime_type_cstr = unsafe { CStr::from_ptr(mime_type_raw) };
    let mime_type = match mime_type_cstr.to_str() {
        Ok(s) => paste::MimeType::Specific(s),
        Err(_) => paste::MimeType::Any,
    };
    let res = paste_driver(mime_type);
    paste_respond(size, res.as_ref().map(|v| v.as_slice())).1
}

#[unsafe(no_mangle)]
pub extern "C" fn paste_auto(size: &mut MaybeUninit<u32>) -> *const c_uchar {
    let res = paste_driver(paste::MimeType::Any);
    paste_respond(size, res.as_ref().map(|v| v.as_slice())).1
}

#[unsafe(no_mangle)]
pub extern "C" fn paste_text(size: &mut MaybeUninit<u32>) -> *const c_uchar {
    let res = paste_driver(paste::MimeType::Any);
    paste_respond(size, res.as_ref().map(|v| v.as_slice())).1
}
