//! Optional dynamic loader for libcamera cameras (Surface Pro 4-6, Book, Go,
//! and other raw ISP sensors only libcamera can read).
//!
//! `omafaze-engine` never links `libcamera` directly: libcamera bumps its
//! SONAME frequently, so an optional add-on (`libomafaze_libcamera.so`) is
//! loaded from its fixed system path only when no V4L2/CAMSS camera is found
//! (or when `device=libcamera[:front|back|external|ir]` is requested).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use crate::{Error, Result};

/// Fixed trusted path for the optional libcamera add-on.
pub const ADDON_PATH: &str = "/usr/lib/omafaze/libomafaze_libcamera.so";
/// ABI version expected by this binary (must match `integration/libcamera/`).
pub const ABI_VERSION: c_int = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    Front,
    Back,
    External,
    Ir,
}

impl Location {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Front => "front",
            Self::Back => "back",
            Self::External => "external",
            Self::Ir => "ir",
        }
    }

    pub fn selector(self) -> &'static str {
        match self {
            Self::Front => "libcamera:front",
            Self::Back => "libcamera:back",
            Self::External => "libcamera:external",
            Self::Ir => "libcamera:ir",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "front" => Some(Self::Front),
            "back" => Some(Self::Back),
            "external" => Some(Self::External),
            "ir" => Some(Self::Ir),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraDesc {
    pub id: String,
    pub model: String,
    pub location: Location,
    pub is_ir: bool,
    pub width: u32,
    pub height: u32,
}

impl CameraDesc {
    pub fn selector(&self) -> &'static str {
        self.location.selector()
    }
}

/// True when running under `libcamerify`, whose V4L2 compat layer already
/// owns the process's single `libcamera::CameraManager`.
pub fn under_libcamerify(ld_preload: Option<&str>) -> bool {
    ld_preload.is_some_and(|v| v.contains("v4l2-compat"))
}

/// Select a libcamera camera from `cameras`. Never auto-picks a back camera;
/// `device` must be `"auto"`, `"libcamera"`, or `"libcamera:<location>"`.
pub fn select<'a>(cameras: &'a [CameraDesc], device: &str, allow_colour: bool) -> Option<&'a CameraDesc> {
    if device == "auto" || device == "libcamera" {
        if let Some(ir) = cameras.iter().find(|c| c.is_ir) {
            return Some(ir);
        }
        if !allow_colour {
            return None;
        }
        return cameras
            .iter()
            .find(|c| c.location == Location::Front)
            .or_else(|| cameras.iter().find(|c| c.location == Location::External));
    }
    let want = device.strip_prefix("libcamera:").and_then(Location::parse)?;
    if want == Location::Ir {
        return cameras.iter().find(|c| c.is_ir);
    }
    cameras
        .iter()
        .find(|c| c.location == want && (c.is_ir || allow_colour || want == Location::Back))
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RawCameraInfo {
    id: [c_char; 256],
    model: [c_char; 128],
    location: c_int, // 0=front, 1=back, 2=external, 3=ir
    is_ir: c_int,
    width: u32,
    height: u32,
}

type FnAbi = unsafe extern "C" fn() -> c_int;
type FnList = unsafe extern "C" fn(*mut RawCameraInfo, c_int) -> c_int;
type FnOpen = unsafe extern "C" fn(*const c_char, c_int, *mut c_char, c_int) -> *mut c_void;
type FnGrab = unsafe extern "C" fn(
    *mut c_void,
    *mut u8,
    usize,
    *mut u32,
    *mut u32,
    *mut c_int,
    c_int,
) -> c_int;
type FnClose = unsafe extern "C" fn(*mut c_void);

struct Addon {
    _handle: *mut c_void,
    list: FnList,
    open: FnOpen,
    grab: FnGrab,
    close: FnClose,
}

// SAFETY: libcamera CameraManager inside the add-on serializes operations with
// its own mutex; callers also hold `ADDON_LOCK` or own an exclusive handle.
unsafe impl Send for Addon {}
unsafe impl Sync for Addon {}

static ADDON: OnceLock<Option<Addon>> = OnceLock::new();
static GRAB_LOCK: Mutex<()> = Mutex::new(());

fn addon_path() -> &'static Path {
    Path::new(ADDON_PATH)
}

fn load_addon() -> Option<&'static Addon> {
    if under_libcamerify(std::env::var("LD_PRELOAD").ok().as_deref()) {
        return None;
    }
    ADDON
        .get_or_init(|| {
            if !addon_path().is_file() {
                return None;
            }
            let cpath = CString::new(ADDON_PATH).ok()?;
            // SAFETY: Fixed root-owned system path verified as regular file.
            let handle = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if handle.is_null() {
                return None;
            }
            unsafe {
                let sym = |name: &[u8]| -> Option<*mut c_void> {
                    let p = libc::dlsym(handle, name.as_ptr().cast());
                    (!p.is_null()).then_some(p)
                };
                let abi: FnAbi = std::mem::transmute(sym(b"omafaze_libcamera_abi\0")?);
                if abi() != ABI_VERSION {
                    libc::dlclose(handle);
                    return None;
                }
                let list: FnList = std::mem::transmute(sym(b"omafaze_libcamera_list\0")?);
                let open: FnOpen = std::mem::transmute(sym(b"omafaze_libcamera_open\0")?);
                let grab: FnGrab = std::mem::transmute(sym(b"omafaze_libcamera_grab\0")?);
                let close: FnClose = std::mem::transmute(sym(b"omafaze_libcamera_close\0")?);
                Some(Addon {
                    _handle: handle,
                    list,
                    open,
                    grab,
                    close,
                })
            }
        })
        .as_ref()
}

pub fn addon_installed() -> bool {
    addon_path().is_file()
}

pub fn addon_loadable() -> bool {
    load_addon().is_some()
}

pub fn enumerate() -> Vec<CameraDesc> {
    let Some(addon) = load_addon() else {
        return Vec::new();
    };
    let mut raw = vec![
        RawCameraInfo {
            id: [0; 256],
            model: [0; 128],
            location: 2,
            is_ir: 0,
            width: 0,
            height: 0,
        };
        16
    ];
    let count = unsafe { (addon.list)(raw.as_mut_ptr(), raw.len() as c_int) };
    if count <= 0 {
        return Vec::new();
    }
    raw.truncate((count as usize).min(raw.len()));
    raw.into_iter()
        .map(|item| {
            let id = unsafe { CStr::from_ptr(item.id.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let model = unsafe { CStr::from_ptr(item.model.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            let location = match item.location {
                0 => Location::Front,
                1 => Location::Back,
                3 => Location::Ir,
                _ => Location::External,
            };
            CameraDesc {
                id,
                model,
                location,
                is_ir: item.is_ir != 0,
                width: item.width,
                height: item.height,
            }
        })
        .collect()
}

pub struct LibcameraFrame {
    pub width: u32,
    pub height: u32,
    pub is_grey: bool,
    pub bytes: Vec<u8>,
}

pub struct LibcameraCapture {
    addon: &'static Addon,
    handle: *mut c_void,
    pub is_ir: bool,
    pub width: u32,
    pub height: u32,
    buf: Vec<u8>,
}

// SAFETY: handle is exclusively owned by this struct and closed on drop.
unsafe impl Send for LibcameraCapture {}

impl LibcameraCapture {
    pub fn open(desc: &CameraDesc) -> Result<Self> {
        let addon = load_addon()
            .ok_or_else(|| Error::Camera("libcamera add-on not installed or outdated".into()))?;
        let cid = CString::new(desc.id.as_str())
            .map_err(|_| Error::Camera("invalid libcamera id".into()))?;
        let mut err = [0 as c_char; 256];
        let handle = unsafe {
            (addon.open)(
                cid.as_ptr(),
                c_int::from(desc.is_ir),
                err.as_mut_ptr(),
                err.len() as c_int,
            )
        };
        if handle.is_null() {
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(Error::Camera(if msg.is_empty() {
                "libcamera open failed".into()
            } else {
                msg
            }));
        }
        Ok(Self {
            addon,
            handle,
            is_ir: desc.is_ir,
            width: if desc.width > 0 { desc.width } else { 640 },
            height: if desc.height > 0 { desc.height } else { 480 },
            buf: vec![0u8; 1280 * 960 * 3],
        })
    }

    pub fn next_frame(&mut self, timeout_ms: i32) -> Result<LibcameraFrame> {
        let _guard = GRAB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut w = 0u32;
        let mut h = 0u32;
        let mut is_grey = 0 as c_int;
        let n = unsafe {
            (self.addon.grab)(
                self.handle,
                self.buf.as_mut_ptr(),
                self.buf.len(),
                &mut w,
                &mut h,
                &mut is_grey,
                timeout_ms,
            )
        };
        if n <= 0 {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "libcamera frame timeout",
            )));
        }
        let n = (n as usize).min(self.buf.len());
        self.width = w;
        self.height = h;
        Ok(LibcameraFrame {
            width: w,
            height: h,
            is_grey: is_grey != 0,
            bytes: self.buf[..n].to_vec(),
        })
    }
}

impl Drop for LibcameraCapture {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.addon.close)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cam(id: &str, location: Location, is_ir: bool) -> CameraDesc {
        CameraDesc {
            id: id.into(),
            model: id.into(),
            location,
            is_ir,
            width: 640,
            height: 480,
        }
    }

    #[test]
    fn never_auto_picks_back_camera_and_prefers_ir_then_front() {
        let back_only = [cam("back", Location::Back, false)];
        assert_eq!(select(&back_only, "auto", true), None);
        assert_eq!(select(&back_only, "libcamera", true), None);
        assert_eq!(
            select(&back_only, "libcamera:back", true).map(|c| c.id.as_str()),
            Some("back")
        );

        let all = [
            cam("back", Location::Back, false),
            cam("front", Location::Front, false),
            cam("ir", Location::Ir, true),
        ];
        assert_eq!(select(&all, "auto", true).map(|c| c.id.as_str()), Some("ir"));
        assert_eq!(
            select(&all, "libcamera:front", true).map(|c| c.id.as_str()),
            Some("front")
        );
        let front_and_back = [cam("back", Location::Back, false), cam("front", Location::Front, false)];
        assert_eq!(
            select(&front_and_back, "auto", true).map(|c| c.id.as_str()),
            Some("front")
        );
        assert_eq!(select(&front_and_back, "auto", false), None);
    }

    #[test]
    fn skips_native_libcamera_under_libcamerify() {
        assert!(under_libcamerify(Some("/usr/lib/libcamera/v4l2-compat.so")));
        assert!(!under_libcamerify(Some("/usr/lib/libfoo.so")));
        assert!(!under_libcamerify(None));
    }
}
