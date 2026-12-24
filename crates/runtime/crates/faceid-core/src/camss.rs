//! Snapdragon CAMSS media-pipeline IR camera discovery and multiplanar capture
//! (matches omaFace PR #27, e.g. Lenovo Yoga Slim 7x with ST VD55G0).
//!
//! When no UVC IR camera is found, walks `/dev/media*` looking for a
//! `qcom-camss` media graph containing a greyscale-only sensor sub-device,
//! plans a route `sensor -> CSIPHY -> CSID -> VFE RDI -> video node`
//! (preferring the second CSID/VFE so it does not collide with libcamera's
//! first route), sets the Y8 format along every pad, toggles any linked flash
//! sub-device to torch mode for the scan, and captures via `VIDIOC_*_MPLANE`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{Error, Result};

// Linux media controller ioctls (`linux/media.h`).
const MEDIA_IOC_DEVICE_INFO: libc::c_ulong = 0xc100_7c00;
const MEDIA_IOC_G_TOPOLOGY: libc::c_ulong = 0xc048_7c04;
const MEDIA_IOC_SETUP_LINK: libc::c_ulong = 0xc034_7c03;
const MEDIA_LNK_FL_ENABLED: u32 = 1;
const MEDIA_INTF_T_V4L_VIDEO: u32 = 0x0002_0001;
const MEDIA_INTF_T_V4L_SUBDEV: u32 = 0x0002_0003;
const MEDIA_ENT_F_CAM_SENSOR: u32 = 0x0002_0001;
const MEDIA_ENT_F_FLASH: u32 = 0x0002_0003;
const MEDIA_ENT_F_IO_V4L: u32 = 0x0001_0001;

// V4L2 subdev format ioctls (`linux/v4l2-subdev.h`).
const VIDIOC_SUBDEV_ENUM_MBUS_CODE: libc::c_ulong = 0xc030_5602;
const VIDIOC_SUBDEV_ENUM_FRAME_SIZE: libc::c_ulong = 0xc040_564a;
const VIDIOC_SUBDEV_S_FMT: libc::c_ulong = 0xc058_5605;
const V4L2_SUBDEV_FORMAT_ACTIVE: u32 = 1;

// V4L2 multiplanar capture ioctls (`linux/videodev2.h`).
const V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
const V4L2_MEMORY_MMAP: u32 = 1;
const V4L2_PIX_FMT_GREY: u32 = u32::from_le_bytes(*b"GREY");
const V4L2_CID_FLASH_LED_MODE: u32 = 0x009c_0901;
const V4L2_FLASH_LED_MODE_NONE: i32 = 0;
const V4L2_FLASH_LED_MODE_TORCH: i32 = 2;

const VIDIOC_S_FMT: libc::c_ulong = 0xc0d0_5605;
const VIDIOC_REQBUFS: libc::c_ulong = 0xc014_5608;
const VIDIOC_QUERYBUF: libc::c_ulong = 0xc058_5609;
const VIDIOC_QBUF: libc::c_ulong = 0xc058_560f;
const VIDIOC_DQBUF: libc::c_ulong = 0xc058_5611;
const VIDIOC_STREAMON: libc::c_ulong = 0x4004_5612;
const VIDIOC_STREAMOFF: libc::c_ulong = 0x4004_5613;
const VIDIOC_S_CTRL: libc::c_ulong = 0xc008_561c;

const MEDIA_BUS_FMT_Y8_1X8: u32 = 0x2001;
const MEDIA_BUS_FMT_Y10_1X10: u32 = 0x200a;
const MEDIA_BUS_FMT_Y12_1X12: u32 = 0x2013;

#[repr(C)]
#[derive(Clone, Copy)]
struct MediaDeviceInfo {
    driver: [u8; 16],
    model: [u8; 32],
    serial: [u8; 40],
    bus_info: [u8; 32],
    media_version: u32,
    hw_revision: u32,
    driver_version: u32,
    reserved: [u32; 31],
}

impl Default for MediaDeviceInfo {
    fn default() -> Self {
        Self {
            driver: [0; 16],
            model: [0; 32],
            serial: [0; 40],
            bus_info: [0; 32],
            media_version: 0,
            hw_revision: 0,
            driver_version: 0,
            reserved: [0; 31],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MediaV2Topology {
    topology_version: u64,
    num_entities: u32,
    reserved1: u32,
    ptr_entities: u64,
    num_interfaces: u32,
    reserved2: u32,
    ptr_interfaces: u64,
    num_pads: u32,
    reserved3: u32,
    ptr_pads: u64,
    num_links: u32,
    reserved4: u32,
    ptr_links: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct MediaV2Entity {
    id: u32,
    name: [u8; 64],
    function: u32,
    flags: u32,
    reserved: [u32; 5],
}

impl Default for MediaV2Entity {
    fn default() -> Self {
        Self {
            id: 0,
            name: [0; 64],
            function: 0,
            flags: 0,
            reserved: [0; 5],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MediaV2Interface {
    id: u32,
    intf_type: u32,
    flags: u32,
    reserved: [u32; 9],
    devnode_major: u32,
    devnode_minor: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MediaV2Pad {
    id: u32,
    entity_id: u32,
    flags: u32,
    index: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MediaV2Link {
    id: u32,
    source_id: u32,
    sink_id: u32,
    flags: u32,
    reserved: [u32; 5],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MediaPadDesc {
    entity: u32,
    index: u16,
    flags: u16,
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MediaLinkDesc {
    source: MediaPadDesc,
    sink: MediaPadDesc,
    flags: u32,
    reserved: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SubdevMbusCodeEnum {
    pad: u32,
    index: u32,
    code: u32,
    which: u32,
    stream: u32,
    reserved: [u32; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SubdevFrameSizeEnum {
    index: u32,
    pad: u32,
    code: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
    which: u32,
    stream: u32,
    reserved: [u32; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MbusFrameFmt {
    width: u32,
    height: u32,
    code: u32,
    field: u32,
    colorspace: u32,
    ycbcr_enc: u16,
    quantization: u16,
    xfer_func: u16,
    flags: u16,
    reserved: [u16; 10],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SubdevFormat {
    which: u32,
    pad: u32,
    format: MbusFrameFmt,
    stream: u32,
    reserved: [u32; 7],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PlanePixFormat {
    sizeimage: u32,
    bytesperline: u32,
    reserved: [u16; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2PixFormatMplane {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    colorspace: u32,
    plane_fmt: [V4l2PlanePixFormat; 8],
    num_planes: u8,
    flags: u8,
    ycbcr_enc: u8,
    quantization: u8,
    xfer_func: u8,
    reserved: [u8; 7],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2FormatMplane {
    buf_type: u32,
    pix_mp: V4l2PixFormatMplane,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2RequestBuffers {
    count: u32,
    buf_type: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Plane {
    bytesused: u32,
    length: u32,
    mem_offset: u32,
    userptr_pad: u32,
    data_offset: u32,
    reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Timeval {
    sec: i64,
    usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct V4l2Buffer {
    index: u32,
    buf_type: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    timestamp: V4l2Timeval,
    timecode: [u32; 4],
    sequence: u32,
    memory: u32,
    m_planes: u64,
    length: u32,
    reserved2: u32,
    request_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct V4l2Control {
    id: u32,
    value: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphEntity {
    pub id: u32,
    pub name: String,
    pub function: u32,
    pub devnode: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphLink {
    pub source_entity: u32,
    pub source_pad: u16,
    pub sink_entity: u32,
    pub sink_pad: u16,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteStep {
    pub source_entity: u32,
    pub source_pad: u16,
    pub sink_entity: u32,
    pub sink_pad: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CamssCamera {
    pub media_path: PathBuf,
    pub video_path: PathBuf,
    pub sensor_name: String,
    pub sensor_devnode: PathBuf,
    pub flash_devnode: Option<PathBuf>,
    pub width: u32,
    pub height: u32,
    pub route: Vec<RouteStep>,
    pub disable_links: Vec<RouteStep>,
    pub subdev_nodes: Vec<PathBuf>,
}

fn c_bytes_str(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

fn is_grey_mbus_code(code: u32) -> bool {
    matches!(code, MEDIA_BUS_FMT_Y8_1X8 | MEDIA_BUS_FMT_Y10_1X10 | MEDIA_BUS_FMT_Y12_1X12)
}

/// Prefer a 640x480 mode when the sensor offers one, else closest width to 640.
pub fn choose_camss_size(sizes: &[(u32, u32)]) -> (u32, u32) {
    if sizes.contains(&(640, 480)) {
        return (640, 480);
    }
    sizes
        .iter()
        .copied()
        .filter(|&(w, h)| w >= 240 && h >= 180)
        .min_by_key(|&(w, _)| w.abs_diff(640))
        .unwrap_or((640, 480))
}

/// Pure route planner for a `qcom-camss` graph: finds
/// `sensor -> CSIPHY -> CSID -> VFE RDI -> video`. Prefers the second CSID/VFE
/// when multiple exist so libcamera's default first route stays undisturbed.
pub fn plan_camss_route(
    entities: &[GraphEntity],
    links: &[GraphLink],
    sensor_id: u32,
) -> Option<(Vec<RouteStep>, Vec<RouteStep>)> {
    let name_of = |id: u32| {
        entities
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.name.as_str())
            .unwrap_or("")
    };
    let is_video = |id: u32| {
        entities
            .iter()
            .find(|e| e.id == id)
            .is_some_and(|e| e.function == MEDIA_ENT_F_IO_V4L && e.devnode.is_some())
    };
    let mut best: Option<(u32, Vec<RouteStep>)> = None;

    for l1 in links.iter().filter(|l| l.source_entity == sensor_id) {
        if !name_of(l1.sink_entity).contains("csiphy") {
            continue;
        }
        for l2 in links.iter().filter(|l| l.source_entity == l1.sink_entity) {
            let csid_name = name_of(l2.sink_entity);
            if !csid_name.contains("csid") {
                continue;
            }
            for l3 in links.iter().filter(|l| l.source_entity == l2.sink_entity) {
                let vfe_name = name_of(l3.sink_entity);
                if !vfe_name.contains("vfe") || !vfe_name.contains("rdi") {
                    continue;
                }
                for l4 in links
                    .iter()
                    .filter(|l| l.source_entity == l3.sink_entity && is_video(l.sink_entity))
                {
                    // Prefer higher CSID/VFE index (e.g. csid1/vfe1) so
                    // libcamera keeps csid0/vfe0 for the colour camera.
                    let score = u32::from(csid_name.contains("csid1") || csid_name.contains("csid2"))
                        * 2
                        + u32::from(vfe_name.contains("vfe1") || vfe_name.contains("vfe2"));
                    if best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
                        let steps = vec![l1, l2, l3, l4]
                            .into_iter()
                            .map(|l| RouteStep {
                                source_entity: l.source_entity,
                                source_pad: l.source_pad,
                                sink_entity: l.sink_entity,
                                sink_pad: l.sink_pad,
                            })
                            .collect();
                        best = Some((score, steps));
                    }
                }
            }
        }
    }
    let (_, route) = best?;
    let on_route: Vec<u32> = route.iter().skip(1).map(|s| s.source_entity).collect();
    let disable_links = links
        .iter()
        .filter(|l| {
            l.enabled
                && (on_route.contains(&l.source_entity) || on_route.contains(&l.sink_entity))
                && !route.iter().any(|s| {
                    s.source_entity == l.source_entity
                        && s.source_pad == l.source_pad
                        && s.sink_entity == l.sink_entity
                        && s.sink_pad == l.sink_pad
                })
        })
        .map(|l| RouteStep {
            source_entity: l.source_entity,
            source_pad: l.source_pad,
            sink_entity: l.sink_entity,
            sink_pad: l.sink_pad,
        })
        .collect();
    Some((route, disable_links))
}

fn devnode_for(major: u32, minor: u32) -> Option<PathBuf> {
    let link = format!("/sys/dev/char/{major}:{minor}");
    let target = fs::read_link(link).ok()?;
    let name = target.file_name()?;
    Some(Path::new("/dev").join(name))
}

fn sensor_grey_sizes(path: &Path) -> Option<Vec<(u32, u32)>> {
    let file = File::open(path).ok()?;
    let fd = file.as_raw_fd();
    let mut codes = Vec::new();
    for idx in 0..32u32 {
        let mut e = SubdevMbusCodeEnum {
            pad: 0,
            index: idx,
            which: V4L2_SUBDEV_FORMAT_ACTIVE,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, VIDIOC_SUBDEV_ENUM_MBUS_CODE, &mut e) } != 0 {
            break;
        }
        codes.push(e.code);
    }
    if codes.is_empty() || !codes.iter().all(|&c| is_grey_mbus_code(c)) {
        return None;
    }
    if !codes.contains(&MEDIA_BUS_FMT_Y8_1X8) {
        return None;
    }
    let mut sizes = Vec::new();
    for idx in 0..32u32 {
        let mut f = SubdevFrameSizeEnum {
            index: idx,
            pad: 0,
            code: MEDIA_BUS_FMT_Y8_1X8,
            which: V4L2_SUBDEV_FORMAT_ACTIVE,
            ..Default::default()
        };
        if unsafe { libc::ioctl(fd, VIDIOC_SUBDEV_ENUM_FRAME_SIZE, &mut f) } != 0 {
            break;
        }
        sizes.push((f.max_width, f.max_height));
    }
    Some(sizes)
}

/// Probe `/dev/media0..15` for a `qcom-camss` IR sensor. Never fails fatally
/// on non-Snapdragon systems or missing media permissions.
pub fn discover() -> Option<CamssCamera> {
    for idx in 0..16 {
        let media_path = PathBuf::from(format!("/dev/media{idx}"));
        if !media_path.exists() {
            continue;
        }
        let Ok(file) = File::open(&media_path) else {
            continue;
        };
        let fd = file.as_raw_fd();
        let mut info = MediaDeviceInfo::default();
        if unsafe { libc::ioctl(fd, MEDIA_IOC_DEVICE_INFO, &mut info) } != 0 {
            continue;
        }
        if c_bytes_str(&info.driver) != "qcom-camss" {
            continue;
        }
        let mut topo = MediaV2Topology::default();
        if unsafe { libc::ioctl(fd, MEDIA_IOC_G_TOPOLOGY, &mut topo) } != 0 {
            continue;
        }
        let mut raw_entities = vec![MediaV2Entity::default(); topo.num_entities as usize];
        let mut raw_ifaces = vec![MediaV2Interface::default(); topo.num_interfaces as usize];
        let mut raw_pads = vec![MediaV2Pad::default(); topo.num_pads as usize];
        let mut raw_links = vec![MediaV2Link::default(); topo.num_links as usize];
        topo.ptr_entities = raw_entities.as_mut_ptr() as u64;
        topo.ptr_interfaces = raw_ifaces.as_mut_ptr() as u64;
        topo.ptr_pads = raw_pads.as_mut_ptr() as u64;
        topo.ptr_links = raw_links.as_mut_ptr() as u64;
        if unsafe { libc::ioctl(fd, MEDIA_IOC_G_TOPOLOGY, &mut topo) } != 0 {
            continue;
        }
        let mut ent_devnode = std::collections::HashMap::<u32, PathBuf>::new();
        for link in &raw_links {
            if let Some(iface) = raw_ifaces.iter().find(|i| i.id == link.source_id)
                && matches!(iface.intf_type, MEDIA_INTF_T_V4L_VIDEO | MEDIA_INTF_T_V4L_SUBDEV)
                && let Some(path) = devnode_for(iface.devnode_major, iface.devnode_minor)
            {
                ent_devnode.insert(link.sink_id, path);
            }
        }
        let entities: Vec<GraphEntity> = raw_entities
            .iter()
            .map(|e| GraphEntity {
                id: e.id,
                name: c_bytes_str(&e.name),
                function: e.function,
                devnode: ent_devnode.get(&e.id).cloned(),
            })
            .collect();
        let links: Vec<GraphLink> = raw_links
            .iter()
            .filter_map(|l| {
                let src = raw_pads.iter().find(|p| p.id == l.source_id)?;
                let dst = raw_pads.iter().find(|p| p.id == l.sink_id)?;
                Some(GraphLink {
                    source_entity: src.entity_id,
                    source_pad: src.index as u16,
                    sink_entity: dst.entity_id,
                    sink_pad: dst.index as u16,
                    enabled: (l.flags & MEDIA_LNK_FL_ENABLED) != 0,
                })
            })
            .collect();
        let flash_devnode = entities
            .iter()
            .find(|e| e.function == MEDIA_ENT_F_FLASH)
            .and_then(|e| e.devnode.clone());
        for sensor in entities.iter().filter(|e| e.function == MEDIA_ENT_F_CAM_SENSOR) {
            let Some(sensor_node) = sensor.devnode.as_ref() else {
                continue;
            };
            let Some(sizes) = sensor_grey_sizes(sensor_node) else {
                continue;
            };
            let Some((route, disable_links)) = plan_camss_route(&entities, &links, sensor.id)
            else {
                continue;
            };
            let video_entity_id = route.last()?.sink_entity;
            let video_path = entities.iter().find(|e| e.id == video_entity_id)?.devnode.clone()?;
            let subdev_nodes: Vec<PathBuf> = route
                .iter()
                .filter_map(|s| {
                    entities
                        .iter()
                        .find(|e| e.id == s.source_entity)
                        .and_then(|e| e.devnode.clone())
                })
                .collect();
            let (width, height) = choose_camss_size(&sizes);
            return Some(CamssCamera {
                media_path,
                video_path,
                sensor_name: sensor.name.clone(),
                sensor_devnode: sensor_node.clone(),
                flash_devnode,
                width,
                height,
                route,
                disable_links,
                subdev_nodes,
            });
        }
    }
    None
}

fn setup_link(media_fd: i32, step: &RouteStep, enable: bool) -> io::Result<()> {
    let mut desc = MediaLinkDesc {
        source: MediaPadDesc {
            entity: step.source_entity,
            index: step.source_pad,
            ..Default::default()
        },
        sink: MediaPadDesc {
            entity: step.sink_entity,
            index: step.sink_pad,
            ..Default::default()
        },
        flags: if enable { MEDIA_LNK_FL_ENABLED } else { 0 },
        ..Default::default()
    };
    if unsafe { libc::ioctl(media_fd, MEDIA_IOC_SETUP_LINK, &mut desc) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_subdev_y8(path: &Path, pad: u32, width: u32, height: u32) -> io::Result<()> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let mut fmt = SubdevFormat {
        which: V4L2_SUBDEV_FORMAT_ACTIVE,
        pad,
        format: MbusFrameFmt {
            width,
            height,
            code: MEDIA_BUS_FMT_Y8_1X8,
            ..Default::default()
        },
        ..Default::default()
    };
    if unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_SUBDEV_S_FMT, &mut fmt) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_flash_mode(path: &Path, mode: i32) {
    if let Ok(file) = OpenOptions::new().read(true).write(true).open(path) {
        let mut ctrl = V4l2Control {
            id: V4L2_CID_FLASH_LED_MODE,
            value: mode,
        };
        unsafe { libc::ioctl(file.as_raw_fd(), VIDIOC_S_CTRL, &mut ctrl) };
    }
}

pub struct CamssFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bytes: Vec<u8>,
}

pub struct CamssCapture {
    video: File,
    flash: Option<PathBuf>,
    maps: Vec<(*mut libc::c_void, usize)>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

// SAFETY: mmap pointers belong exclusively to this capture instance and are
// unmapped in Drop before `video` closes.
unsafe impl Send for CamssCapture {}

impl CamssCapture {
    pub fn open(cam: &CamssCamera) -> Result<Self> {
        let media = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&cam.media_path)
            .map_err(|e| Error::Camera(format!("{}: {e}", cam.media_path.display())))?;
        let mfd = media.as_raw_fd();
        for link in &cam.disable_links {
            let _ = setup_link(mfd, link, false);
        }
        for step in &cam.route {
            setup_link(mfd, step, true)
                .map_err(|e| Error::Camera(format!("CAMSS link failed: {e}")))?;
        }
        for (idx, step) in cam.route.iter().enumerate() {
            if let Some(subdev) = cam.subdev_nodes.get(idx) {
                let _ = set_subdev_y8(subdev, u32::from(step.source_pad), cam.width, cam.height);
            }
        }
        let video = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&cam.video_path)
            .map_err(|e| Error::Camera(format!("{}: {e}", cam.video_path.display())))?;
        let vfd = video.as_raw_fd();
        let mut fmt = V4l2FormatMplane {
            buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            pix_mp: V4l2PixFormatMplane {
                width: cam.width,
                height: cam.height,
                pixelformat: V4L2_PIX_FMT_GREY,
                num_planes: 1,
                ..Default::default()
            },
        };
        if unsafe { libc::ioctl(vfd, VIDIOC_S_FMT, &mut fmt) } != 0 {
            return Err(Error::Camera(format!(
                "CAMSS S_FMT failed: {}",
                io::Error::last_os_error()
            )));
        }
        let width = fmt.pix_mp.width;
        let height = fmt.pix_mp.height;
        let stride = fmt.pix_mp.plane_fmt[0].bytesperline.max(width);
        let mut req = V4l2RequestBuffers {
            count: 4,
            buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            memory: V4L2_MEMORY_MMAP,
            ..Default::default()
        };
        if unsafe { libc::ioctl(vfd, VIDIOC_REQBUFS, &mut req) } != 0 || req.count == 0 {
            return Err(Error::Camera("CAMSS REQBUFS failed".into()));
        }
        let mut maps = Vec::new();
        for i in 0..req.count {
            let mut plane = V4l2Plane::default();
            let mut buf = V4l2Buffer {
                index: i,
                buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
                memory: V4L2_MEMORY_MMAP,
                m_planes: (&mut plane as *mut V4l2Plane) as u64,
                length: 1,
                ..Default::default()
            };
            if unsafe { libc::ioctl(vfd, VIDIOC_QUERYBUF, &mut buf) } != 0 {
                return Err(Error::Camera("CAMSS QUERYBUF failed".into()));
            }
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    plane.length as usize,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    vfd,
                    plane.mem_offset as libc::off_t,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(Error::Camera("CAMSS mmap failed".into()));
            }
            maps.push((ptr, plane.length as usize));
            if unsafe { libc::ioctl(vfd, VIDIOC_QBUF, &mut buf) } != 0 {
                return Err(Error::Camera("CAMSS QBUF failed".into()));
            }
        }
        if let Some(flash) = &cam.flash_devnode {
            set_flash_mode(flash, V4L2_FLASH_LED_MODE_TORCH);
        }
        let mut buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        if unsafe { libc::ioctl(vfd, VIDIOC_STREAMON, &mut buf_type) } != 0 {
            if let Some(flash) = &cam.flash_devnode {
                set_flash_mode(flash, V4L2_FLASH_LED_MODE_NONE);
            }
            return Err(Error::Camera("CAMSS STREAMON failed".into()));
        }
        Ok(Self {
            video,
            flash: cam.flash_devnode.clone(),
            maps,
            width,
            height,
            stride,
        })
    }

    pub fn next_frame(&mut self, timeout: Duration) -> Result<CamssFrame> {
        let vfd = self.video.as_raw_fd();
        let mut pfd = libc::pollfd {
            fd: vfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc <= 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "CAMSS poll timeout",
            )));
        }
        let mut plane = V4l2Plane::default();
        let mut buf = V4l2Buffer {
            buf_type: V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE,
            memory: V4L2_MEMORY_MMAP,
            m_planes: (&mut plane as *mut V4l2Plane) as u64,
            length: 1,
            ..Default::default()
        };
        if unsafe { libc::ioctl(vfd, VIDIOC_DQBUF, &mut buf) } != 0 {
            return Err(Error::Camera(format!(
                "CAMSS DQBUF failed: {}",
                io::Error::last_os_error()
            )));
        }
        let idx = buf.index as usize;
        let (ptr, map_len) = *self
            .maps
            .get(idx)
            .ok_or_else(|| Error::Camera("CAMSS buffer index out of range".into()))?;
        let used = (plane.bytesused as usize).min(map_len);
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, used) }.to_vec();
        let _ = unsafe { libc::ioctl(vfd, VIDIOC_QBUF, &mut buf) };
        Ok(CamssFrame {
            width: self.width,
            height: self.height,
            stride: self.stride,
            bytes,
        })
    }
}

impl Drop for CamssCapture {
    fn drop(&mut self) {
        let mut buf_type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        unsafe { libc::ioctl(self.video.as_raw_fd(), VIDIOC_STREAMOFF, &mut buf_type) };
        if let Some(flash) = &self.flash {
            set_flash_mode(flash, V4L2_FLASH_LED_MODE_NONE);
        }
        for (ptr, len) in self.maps.drain(..) {
            unsafe { libc::munmap(ptr, len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(id: u32, name: &str, function: u32, dev: Option<&str>) -> GraphEntity {
        GraphEntity {
            id,
            name: name.into(),
            function,
            devnode: dev.map(PathBuf::from),
        }
    }

    #[test]
    fn prefers_second_csid_and_vfe_and_disables_conflicting_links() {
        let entities = vec![
            ent(1, "vd55g0 10-0010", MEDIA_ENT_F_CAM_SENSOR, Some("/dev/v4l-subdev1")),
            ent(2, "msm_csiphy0", 0, Some("/dev/v4l-subdev2")),
            ent(3, "msm_csid0", 0, Some("/dev/v4l-subdev3")),
            ent(4, "msm_csid1", 0, Some("/dev/v4l-subdev4")),
            ent(5, "msm_vfe0_rdi0", 0, Some("/dev/v4l-subdev5")),
            ent(6, "msm_vfe1_rdi0", 0, Some("/dev/v4l-subdev6")),
            ent(7, "msm_vfe0_video0", MEDIA_ENT_F_IO_V4L, Some("/dev/video5")),
            ent(8, "msm_vfe1_video0", MEDIA_ENT_F_IO_V4L, Some("/dev/video6")),
            ent(9, "ov02c10", MEDIA_ENT_F_CAM_SENSOR, Some("/dev/v4l-subdev9")),
        ];
        let links = vec![
            GraphLink { source_entity: 1, source_pad: 0, sink_entity: 2, sink_pad: 0, enabled: false },
            GraphLink { source_entity: 2, source_pad: 1, sink_entity: 3, sink_pad: 0, enabled: true },
            GraphLink { source_entity: 2, source_pad: 1, sink_entity: 4, sink_pad: 0, enabled: false },
            GraphLink { source_entity: 3, source_pad: 1, sink_entity: 5, sink_pad: 0, enabled: true },
            GraphLink { source_entity: 4, source_pad: 1, sink_entity: 6, sink_pad: 0, enabled: false },
            GraphLink { source_entity: 5, source_pad: 1, sink_entity: 7, sink_pad: 0, enabled: false },
            GraphLink { source_entity: 6, source_pad: 1, sink_entity: 8, sink_pad: 0, enabled: false },
            GraphLink { source_entity: 9, source_pad: 0, sink_entity: 2, sink_pad: 0, enabled: true },
        ];
        let (route, disable) = plan_camss_route(&entities, &links, 1).unwrap();
        assert_eq!(route.last().unwrap().sink_entity, 8);
        assert!(disable.iter().any(|l| l.source_entity == 9 && l.sink_entity == 2));
        assert!(disable.iter().any(|l| l.source_entity == 2 && l.sink_entity == 3));
    }

    #[test]
    fn prefers_640x480_or_closest_width() {
        assert_eq!(choose_camss_size(&[(1280, 960), (640, 480), (320, 240)]), (640, 480));
        assert_eq!(choose_camss_size(&[(640, 360), (1280, 720)]), (640, 360));
    }
}
