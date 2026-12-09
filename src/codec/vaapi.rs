//! VA-API H.264 encode and decode, loaded at run time (`libva.so.2`,
//! `libva-drm.so.2`) so the binary runs on machines without a GPU driver:
//! every `open` then fails and the software codec is used.
//!
//! The GPU is reached through a DRM render node (`/dev/dri/renderD128` and
//! up, or `NIRUREMOTE_VAAPI_DEVICE`), so no display server is involved.
//!
//! Encoder: IPPP with one reference, no B frames, an IDR only on the first
//! frame and when asked, VBR (or CBR) whose rate changes in place. We write
//! SPS/PPS ourselves (POC type 2, cropping, no reordering) and pass them as
//! packed headers when the driver takes them. Each call waits for its frame
//! and returns it, so there is no pipeline delay.
//!
//! Decoder: parses SPS/PPS/slice headers itself (see `h264parse`), keeps
//! the reference list, and reads each picture back into planar 4:2:0.
//! Streams it does not handle (B slices, interlace, scaling lists, FMO,
//! POC type 1, other than 8-bit 4:2:0) give an error, so the caller can use
//! the software decoder for the session.

use super::h264parse::{self, Dpb, Pps, RefPic, SliceHeader, Sps, StreamParams};
use super::{Encoded, Planes, VideoDecoder, VideoEncoder};
use crate::convert::Yuv420;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::sync::OnceLock;

type VADisplay = *mut c_void;
type VAStatus = c_int;
type Id = c_uint;

const VA_STATUS_SUCCESS: VAStatus = 0;
const VA_INVALID_ID: Id = 0xffff_ffff;
const VA_ATTRIB_NOT_SUPPORTED: u32 = 0x8000_0000;

const PROFILE_H264_MAIN: i32 = 6;
const PROFILE_H264_HIGH: i32 = 7;
const PROFILE_H264_CONSTRAINED_BASELINE: i32 = 13;
const ENTRYPOINT_VLD: i32 = 1;
const ENTRYPOINT_ENC_SLICE: i32 = 6;
const ENTRYPOINT_ENC_SLICE_LP: i32 = 8;

const ATTRIB_RT_FORMAT: i32 = 0;
const ATTRIB_RATE_CONTROL: i32 = 5;
const ATTRIB_ENC_PACKED_HEADERS: i32 = 10;

const RT_FORMAT_YUV420: u32 = 0x1;
const RC_CBR: u32 = 0x2;
const RC_VBR: u32 = 0x4;
const RC_CQP: u32 = 0x10;
const PACKED_HEADER_SEQUENCE: u32 = 0x1;
const PACKED_HEADER_PICTURE: u32 = 0x2;
const PACKED_HEADER_SLICE: u32 = 0x4;
const PACKED_TYPE_SEQUENCE: u32 = 1;
const PACKED_TYPE_PICTURE: u32 = 2;
const PACKED_TYPE_SLICE: u32 = 3;
const PROGRESSIVE: c_int = 1;
const FOURCC_NV12: u32 = 0x3231_564E;

const BUFFER_PICTURE_PARAMETER: c_int = 0;
const BUFFER_IQ_MATRIX: c_int = 1;
const BUFFER_SLICE_PARAMETER: c_int = 4;
const BUFFER_SLICE_DATA: c_int = 5;
const BUFFER_ENC_CODED: c_int = 21;
const BUFFER_ENC_SEQUENCE: c_int = 22;
const BUFFER_ENC_PICTURE: c_int = 23;
const BUFFER_ENC_SLICE: c_int = 24;
const BUFFER_ENC_PACKED_HEADER_PARAMETER: c_int = 25;
const BUFFER_ENC_PACKED_HEADER_DATA: c_int = 26;
const BUFFER_ENC_MISC_PARAMETER: c_int = 27;

const MISC_FRAME_RATE: u32 = 0;
const MISC_RATE_CONTROL: u32 = 1;
const MISC_HRD: u32 = 5;

const PICTURE_INVALID: u32 = 0x1;
const PICTURE_SHORT_TERM: u32 = 0x8;
const PICTURE_LONG_TERM: u32 = 0x10;
const CODED_SLICE_OVERFLOW: u32 = 0x100;

// Layouts below follow va.h / va_enc_h264.h of libva 2.x; the tests check
// every size against the C compiler's answer for libva 2.22.

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ConfigAttrib {
    kind: i32,
    value: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ImageFormat {
    fourcc: u32,
    byte_order: u32,
    bits_per_pixel: u32,
    depth: u32,
    red_mask: u32,
    green_mask: u32,
    blue_mask: u32,
    alpha_mask: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Image {
    image_id: Id,
    format: ImageFormat,
    buf: Id,
    width: u16,
    height: u16,
    data_size: u32,
    num_planes: u32,
    pitches: [u32; 3],
    offsets: [u32; 3],
    num_palette_entries: i32,
    entry_bytes: i32,
    component_order: [i8; 4],
    reserved: [u32; 4],
}

#[repr(C)]
struct CodedBufferSegment {
    size: u32,
    bit_offset: u32,
    status: u32,
    reserved: u32,
    buf: *mut c_void,
    next: *mut c_void,
    va_reserved: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PictureH264 {
    picture_id: Id,
    frame_idx: u32,
    flags: u32,
    top_field_order_cnt: i32,
    bottom_field_order_cnt: i32,
    reserved: [u32; 4],
}

impl PictureH264 {
    const INVALID: PictureH264 = PictureH264 {
        picture_id: VA_INVALID_ID,
        frame_idx: 0,
        flags: PICTURE_INVALID,
        top_field_order_cnt: 0,
        bottom_field_order_cnt: 0,
        reserved: [0; 4],
    };
}

#[repr(C)]
struct PictureParameterBufferH264 {
    curr_pic: PictureH264,
    reference_frames: [PictureH264; 16],
    picture_width_in_mbs_minus1: u16,
    picture_height_in_mbs_minus1: u16,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    num_ref_frames: u8,
    seq_fields: u32,
    num_slice_groups_minus1: u8,
    slice_group_map_type: u8,
    slice_group_change_rate_minus1: u16,
    pic_init_qp_minus26: i8,
    pic_init_qs_minus26: i8,
    chroma_qp_index_offset: i8,
    second_chroma_qp_index_offset: i8,
    pic_fields: u32,
    frame_num: u16,
    reserved: [u32; 8],
}

#[repr(C)]
struct IqMatrixBufferH264 {
    scaling_list_4x4: [[u8; 16]; 6],
    scaling_list_8x8: [[u8; 64]; 2],
    reserved: [u32; 4],
}

#[repr(C)]
struct SliceParameterBufferH264 {
    slice_data_size: u32,
    slice_data_offset: u32,
    slice_data_flag: u32,
    slice_data_bit_offset: u16,
    first_mb_in_slice: u16,
    slice_type: u8,
    direct_spatial_mv_pred_flag: u8,
    num_ref_idx_l0_active_minus1: u8,
    num_ref_idx_l1_active_minus1: u8,
    cabac_init_idc: u8,
    slice_qp_delta: i8,
    disable_deblocking_filter_idc: u8,
    slice_alpha_c0_offset_div2: i8,
    slice_beta_offset_div2: i8,
    ref_pic_list0: [PictureH264; 32],
    ref_pic_list1: [PictureH264; 32],
    luma_log2_weight_denom: u8,
    chroma_log2_weight_denom: u8,
    luma_weight_l0_flag: u8,
    luma_weight_l0: [i16; 32],
    luma_offset_l0: [i16; 32],
    chroma_weight_l0_flag: u8,
    chroma_weight_l0: [[i16; 2]; 32],
    chroma_offset_l0: [[i16; 2]; 32],
    luma_weight_l1_flag: u8,
    luma_weight_l1: [i16; 32],
    luma_offset_l1: [i16; 32],
    chroma_weight_l1_flag: u8,
    chroma_weight_l1: [[i16; 2]; 32],
    chroma_offset_l1: [[i16; 2]; 32],
    reserved: [u32; 4],
}

#[repr(C)]
struct EncSequenceParameterBufferH264 {
    seq_parameter_set_id: u8,
    level_idc: u8,
    intra_period: u32,
    intra_idr_period: u32,
    ip_period: u32,
    bits_per_second: u32,
    max_num_ref_frames: u32,
    picture_width_in_mbs: u16,
    picture_height_in_mbs: u16,
    seq_fields: u32,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    num_ref_frames_in_pic_order_cnt_cycle: u8,
    offset_for_non_ref_pic: i32,
    offset_for_top_to_bottom_field: i32,
    offset_for_ref_frame: [i32; 256],
    frame_cropping_flag: u8,
    frame_crop_left_offset: u32,
    frame_crop_right_offset: u32,
    frame_crop_top_offset: u32,
    frame_crop_bottom_offset: u32,
    vui_parameters_present_flag: u8,
    vui_fields: u32,
    aspect_ratio_idc: u8,
    sar_width: u32,
    sar_height: u32,
    num_units_in_tick: u32,
    time_scale: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct EncPictureParameterBufferH264 {
    curr_pic: PictureH264,
    reference_frames: [PictureH264; 16],
    coded_buf: Id,
    pic_parameter_set_id: u8,
    seq_parameter_set_id: u8,
    last_picture: u8,
    frame_num: u16,
    pic_init_qp: u8,
    num_ref_idx_l0_active_minus1: u8,
    num_ref_idx_l1_active_minus1: u8,
    chroma_qp_index_offset: i8,
    second_chroma_qp_index_offset: i8,
    pic_fields: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct EncSliceParameterBufferH264 {
    macroblock_address: u32,
    num_macroblocks: u32,
    macroblock_info: Id,
    slice_type: u8,
    pic_parameter_set_id: u8,
    idr_pic_id: u16,
    pic_order_cnt_lsb: u16,
    delta_pic_order_cnt_bottom: i32,
    delta_pic_order_cnt: [i32; 2],
    direct_spatial_mv_pred_flag: u8,
    num_ref_idx_active_override_flag: u8,
    num_ref_idx_l0_active_minus1: u8,
    num_ref_idx_l1_active_minus1: u8,
    ref_pic_list0: [PictureH264; 32],
    ref_pic_list1: [PictureH264; 32],
    luma_log2_weight_denom: u8,
    chroma_log2_weight_denom: u8,
    luma_weight_l0_flag: u8,
    luma_weight_l0: [i16; 32],
    luma_offset_l0: [i16; 32],
    chroma_weight_l0_flag: u8,
    chroma_weight_l0: [[i16; 2]; 32],
    chroma_offset_l0: [[i16; 2]; 32],
    luma_weight_l1_flag: u8,
    luma_weight_l1: [i16; 32],
    luma_offset_l1: [i16; 32],
    chroma_weight_l1_flag: u8,
    chroma_weight_l1: [[i16; 2]; 32],
    chroma_offset_l1: [[i16; 2]; 32],
    cabac_init_idc: u8,
    slice_qp_delta: i8,
    disable_deblocking_filter_idc: u8,
    slice_alpha_c0_offset_div2: i8,
    slice_beta_offset_div2: i8,
    reserved: [u32; 4],
}

#[repr(C)]
struct EncMiscParameterRateControl {
    bits_per_second: u32,
    target_percentage: u32,
    window_size: u32,
    initial_qp: u32,
    min_qp: u32,
    basic_unit_size: u32,
    rc_flags: u32,
    icq_quality_factor: u32,
    max_qp: u32,
    quality_factor: u32,
    target_frame_size: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct EncMiscParameterFrameRate {
    framerate: u32,
    framerate_flags: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct EncMiscParameterHrd {
    initial_buffer_fullness: u32,
    buffer_size: u32,
    reserved: [u32; 4],
}

#[repr(C)]
struct EncPackedHeaderParameterBuffer {
    kind: u32,
    bit_length: u32,
    has_emulation_bytes: u8,
    reserved: [u32; 4],
}

/// All-zero value of a plain C struct.
fn zeroed<T>() -> T {
    // SAFETY: only used for the repr(C) structs above, which consist of
    // integers, arrays of integers and raw pointers; all-zero is valid.
    unsafe { std::mem::zeroed() }
}

struct Api {
    _va: libloading::Library,
    _drm: libloading::Library,
    get_display_drm: unsafe extern "C" fn(c_int) -> VADisplay,
    set_info_callback:
        Option<unsafe extern "C" fn(VADisplay, *const c_void, *mut c_void) -> *const c_void>,
    set_error_callback:
        Option<unsafe extern "C" fn(VADisplay, *const c_void, *mut c_void) -> *const c_void>,
    initialize: unsafe extern "C" fn(VADisplay, *mut c_int, *mut c_int) -> VAStatus,
    terminate: unsafe extern "C" fn(VADisplay) -> VAStatus,
    error_str: unsafe extern "C" fn(VAStatus) -> *const c_char,
    query_vendor_string: unsafe extern "C" fn(VADisplay) -> *const c_char,
    max_num_profiles: unsafe extern "C" fn(VADisplay) -> c_int,
    query_config_profiles: unsafe extern "C" fn(VADisplay, *mut i32, *mut c_int) -> VAStatus,
    max_num_entrypoints: unsafe extern "C" fn(VADisplay) -> c_int,
    query_config_entrypoints:
        unsafe extern "C" fn(VADisplay, i32, *mut i32, *mut c_int) -> VAStatus,
    get_config_attributes:
        unsafe extern "C" fn(VADisplay, i32, i32, *mut ConfigAttrib, c_int) -> VAStatus,
    create_config:
        unsafe extern "C" fn(VADisplay, i32, i32, *mut ConfigAttrib, c_int, *mut Id) -> VAStatus,
    destroy_config: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    create_surfaces: unsafe extern "C" fn(
        VADisplay,
        c_uint,
        c_uint,
        c_uint,
        *mut Id,
        c_uint,
        *mut c_void,
        c_uint,
    ) -> VAStatus,
    destroy_surfaces: unsafe extern "C" fn(VADisplay, *mut Id, c_int) -> VAStatus,
    create_context: unsafe extern "C" fn(
        VADisplay,
        Id,
        c_int,
        c_int,
        c_int,
        *mut Id,
        c_int,
        *mut Id,
    ) -> VAStatus,
    destroy_context: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    create_buffer: unsafe extern "C" fn(
        VADisplay,
        Id,
        c_int,
        c_uint,
        c_uint,
        *mut c_void,
        *mut Id,
    ) -> VAStatus,
    destroy_buffer: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    map_buffer: unsafe extern "C" fn(VADisplay, Id, *mut *mut c_void) -> VAStatus,
    unmap_buffer: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    begin_picture: unsafe extern "C" fn(VADisplay, Id, Id) -> VAStatus,
    render_picture: unsafe extern "C" fn(VADisplay, Id, *mut Id, c_int) -> VAStatus,
    end_picture: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    sync_surface: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    derive_image: unsafe extern "C" fn(VADisplay, Id, *mut Image) -> VAStatus,
    create_image:
        unsafe extern "C" fn(VADisplay, *mut ImageFormat, c_int, c_int, *mut Image) -> VAStatus,
    destroy_image: unsafe extern "C" fn(VADisplay, Id) -> VAStatus,
    get_image: unsafe extern "C" fn(VADisplay, Id, c_int, c_int, c_uint, c_uint, Id) -> VAStatus,
    put_image: unsafe extern "C" fn(
        VADisplay,
        Id,
        Id,
        c_int,
        c_int,
        c_uint,
        c_uint,
        c_int,
        c_int,
        c_uint,
        c_uint,
    ) -> VAStatus,
}

fn symbol<T: Copy>(library: &libloading::Library, name: &str) -> Result<T, String> {
    // SAFETY: the caller names the C prototype from va.h as `T`.
    unsafe {
        library
            .get::<T>(name.as_bytes())
            .map(|symbol| *symbol)
            .map_err(|error| format!("{name}: {error}"))
    }
}

impl Api {
    fn load() -> Result<Api, String> {
        // SAFETY: loading libva runs its (trusted, system) constructors.
        let va = unsafe { libloading::Library::new("libva.so.2") }
            .map_err(|error| format!("libva.so.2: {error}"))?;
        let drm = unsafe { libloading::Library::new("libva-drm.so.2") }
            .map_err(|error| format!("libva-drm.so.2: {error}"))?;
        Ok(Api {
            get_display_drm: symbol(&drm, "vaGetDisplayDRM")?,
            set_info_callback: symbol(&va, "vaSetInfoCallback").ok(),
            set_error_callback: symbol(&va, "vaSetErrorCallback").ok(),
            initialize: symbol(&va, "vaInitialize")?,
            terminate: symbol(&va, "vaTerminate")?,
            error_str: symbol(&va, "vaErrorStr")?,
            query_vendor_string: symbol(&va, "vaQueryVendorString")?,
            max_num_profiles: symbol(&va, "vaMaxNumProfiles")?,
            query_config_profiles: symbol(&va, "vaQueryConfigProfiles")?,
            max_num_entrypoints: symbol(&va, "vaMaxNumEntrypoints")?,
            query_config_entrypoints: symbol(&va, "vaQueryConfigEntrypoints")?,
            get_config_attributes: symbol(&va, "vaGetConfigAttributes")?,
            create_config: symbol(&va, "vaCreateConfig")?,
            destroy_config: symbol(&va, "vaDestroyConfig")?,
            create_surfaces: symbol(&va, "vaCreateSurfaces")?,
            destroy_surfaces: symbol(&va, "vaDestroySurfaces")?,
            create_context: symbol(&va, "vaCreateContext")?,
            destroy_context: symbol(&va, "vaDestroyContext")?,
            create_buffer: symbol(&va, "vaCreateBuffer")?,
            destroy_buffer: symbol(&va, "vaDestroyBuffer")?,
            map_buffer: symbol(&va, "vaMapBuffer")?,
            unmap_buffer: symbol(&va, "vaUnmapBuffer")?,
            begin_picture: symbol(&va, "vaBeginPicture")?,
            render_picture: symbol(&va, "vaRenderPicture")?,
            end_picture: symbol(&va, "vaEndPicture")?,
            sync_surface: symbol(&va, "vaSyncSurface")?,
            derive_image: symbol(&va, "vaDeriveImage")?,
            create_image: symbol(&va, "vaCreateImage")?,
            destroy_image: symbol(&va, "vaDestroyImage")?,
            get_image: symbol(&va, "vaGetImage")?,
            put_image: symbol(&va, "vaPutImage")?,
            _va: va,
            _drm: drm,
        })
    }
}

fn api() -> Result<&'static Api, String> {
    static API: OnceLock<Result<Api, String>> = OnceLock::new();
    API.get_or_init(Api::load).as_ref().map_err(Clone::clone)
}

/// An initialised VA display on one render node.
struct Display {
    api: &'static Api,
    dpy: VADisplay,
    fd: c_int,
    node: String,
    vendor: String,
}

impl Display {
    fn open(path: &str) -> Result<Display, String> {
        let api = api()?;
        let c_path = CString::new(path).map_err(|_| "bad device path".to_string())?;
        // SAFETY: plain open(2) of a NUL-terminated path.
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(format!("{path}: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: fd is an open DRM node; libva keeps it until vaTerminate.
        let dpy = unsafe { (api.get_display_drm)(fd) };
        if dpy.is_null() {
            unsafe { libc::close(fd) };
            return Err(format!("{path}: vaGetDisplayDRM failed"));
        }
        // SAFETY: dpy is valid; a NULL callback silences libva's messages.
        unsafe {
            if let Some(set) = api.set_info_callback {
                set(dpy, std::ptr::null(), std::ptr::null_mut());
            }
            if let Some(set) = api.set_error_callback {
                set(dpy, std::ptr::null(), std::ptr::null_mut());
            }
        }
        let mut display = Display {
            api,
            dpy,
            fd,
            node: path.rsplit('/').next().unwrap_or(path).to_string(),
            vendor: String::new(),
        };
        let (mut major, mut minor) = (0, 0);
        // SAFETY: valid display and out pointers.
        let status = unsafe { (api.initialize)(dpy, &mut major, &mut minor) };
        display.check(status, "vaInitialize")?;
        // SAFETY: returns a static string owned by the driver.
        let vendor = unsafe { (api.query_vendor_string)(dpy) };
        if !vendor.is_null() {
            display.vendor = unsafe { CStr::from_ptr(vendor) }
                .to_string_lossy()
                .into_owned();
        }
        Ok(display)
    }

    fn check(&self, status: VAStatus, what: &str) -> Result<(), String> {
        if status == VA_STATUS_SUCCESS {
            return Ok(());
        }
        // SAFETY: vaErrorStr returns a static string.
        let text = unsafe { CStr::from_ptr((self.api.error_str)(status)) }.to_string_lossy();
        Err(format!("{} {what}: {text}", self.node))
    }

    /// Short driver name for messages: `iHD`, `radeonsi`, ...
    fn driver(&self) -> String {
        for name in [
            "radeonsi", "iHD", "i965", "nouveau", "nvidia", "r600", "d3d12",
        ] {
            if self.vendor.contains(name) {
                return name.into();
            }
        }
        self.vendor
            .split_whitespace()
            .next()
            .unwrap_or("unknown")
            .into()
    }

    fn profiles(&self) -> Vec<i32> {
        // SAFETY: buffers sized by the matching vaMaxNum* call.
        unsafe {
            let max = (self.api.max_num_profiles)(self.dpy).max(0);
            let mut list = vec![0i32; max as usize];
            let mut count = 0;
            if (self.api.query_config_profiles)(self.dpy, list.as_mut_ptr(), &mut count)
                != VA_STATUS_SUCCESS
            {
                return Vec::new();
            }
            list.truncate(count.clamp(0, max) as usize);
            list
        }
    }

    fn entrypoints(&self, profile: i32) -> Vec<i32> {
        // SAFETY: as above.
        unsafe {
            let max = (self.api.max_num_entrypoints)(self.dpy).max(0);
            let mut list = vec![0i32; max as usize];
            let mut count = 0;
            if (self.api.query_config_entrypoints)(self.dpy, profile, list.as_mut_ptr(), &mut count)
                != VA_STATUS_SUCCESS
            {
                return Vec::new();
            }
            list.truncate(count.clamp(0, max) as usize);
            list
        }
    }

    /// Attribute values (VA_ATTRIB_NOT_SUPPORTED where unsupported).
    fn attributes(&self, profile: i32, entrypoint: i32, kinds: &[i32]) -> Vec<u32> {
        let mut list: Vec<ConfigAttrib> = kinds
            .iter()
            .map(|&kind| ConfigAttrib { kind, value: 0 })
            .collect();
        // SAFETY: list has kinds.len() entries.
        let status = unsafe {
            (self.api.get_config_attributes)(
                self.dpy,
                profile,
                entrypoint,
                list.as_mut_ptr(),
                list.len() as c_int,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return vec![VA_ATTRIB_NOT_SUPPORTED; kinds.len()];
        }
        list.iter().map(|attribute| attribute.value).collect()
    }

    /// (profile, entrypoint) for H.264 encoding, if any.
    fn encode_profile(&self) -> Option<(i32, i32)> {
        let profiles = self.profiles();
        for profile in [
            PROFILE_H264_MAIN,
            PROFILE_H264_HIGH,
            PROFILE_H264_CONSTRAINED_BASELINE,
        ] {
            if !profiles.contains(&profile) {
                continue;
            }
            let entrypoints = self.entrypoints(profile);
            for entrypoint in [ENTRYPOINT_ENC_SLICE, ENTRYPOINT_ENC_SLICE_LP] {
                if entrypoints.contains(&entrypoint) {
                    return Some((profile, entrypoint));
                }
            }
        }
        None
    }

    /// Profile to create the H.264 decode config with, if any.
    fn decode_profile(&self) -> Option<i32> {
        let profiles = self.profiles();
        [
            PROFILE_H264_HIGH,
            PROFILE_H264_MAIN,
            PROFILE_H264_CONSTRAINED_BASELINE,
        ]
        .into_iter()
        .find(|&profile| {
            profiles.contains(&profile) && self.entrypoints(profile).contains(&ENTRYPOINT_VLD)
        })
    }

    fn create_config(
        &self,
        profile: i32,
        entrypoint: i32,
        attributes: &mut [ConfigAttrib],
    ) -> Result<Id, String> {
        let mut config = VA_INVALID_ID;
        // SAFETY: valid display, attribute slice and out pointer.
        let status = unsafe {
            (self.api.create_config)(
                self.dpy,
                profile,
                entrypoint,
                attributes.as_mut_ptr(),
                attributes.len() as c_int,
                &mut config,
            )
        };
        self.check(status, "vaCreateConfig")?;
        Ok(config)
    }

    fn create_surfaces(&self, width: u32, height: u32, count: usize) -> Result<Vec<Id>, String> {
        let mut surfaces = vec![VA_INVALID_ID; count];
        // SAFETY: surfaces has `count` entries; no attribute list.
        let status = unsafe {
            (self.api.create_surfaces)(
                self.dpy,
                RT_FORMAT_YUV420,
                width,
                height,
                surfaces.as_mut_ptr(),
                count as c_uint,
                std::ptr::null_mut(),
                0,
            )
        };
        self.check(status, "vaCreateSurfaces")?;
        Ok(surfaces)
    }

    fn create_context(
        &self,
        config: Id,
        width: u32,
        height: u32,
        surfaces: &mut [Id],
    ) -> Result<Id, String> {
        let mut context = VA_INVALID_ID;
        // SAFETY: valid ids and out pointer.
        let status = unsafe {
            (self.api.create_context)(
                self.dpy,
                config,
                width as c_int,
                height as c_int,
                PROGRESSIVE,
                surfaces.as_mut_ptr(),
                surfaces.len() as c_int,
                &mut context,
            )
        };
        self.check(status, "vaCreateContext")?;
        Ok(context)
    }

    /// A buffer holding a copy of `size` bytes at `data` (or uninitialised
    /// when `data` is null).
    fn create_buffer_raw(
        &self,
        context: Id,
        kind: c_int,
        size: usize,
        data: *const c_void,
    ) -> Result<Id, String> {
        let mut id = VA_INVALID_ID;
        // SAFETY: libva copies `size` bytes from `data` (or allocates).
        let status = unsafe {
            (self.api.create_buffer)(
                self.dpy,
                context,
                kind,
                size as c_uint,
                1,
                data as *mut c_void,
                &mut id,
            )
        };
        self.check(status, "vaCreateBuffer")?;
        Ok(id)
    }

    fn map(&self, buffer: Id) -> Result<*mut u8, String> {
        let mut pointer = std::ptr::null_mut();
        // SAFETY: valid buffer id and out pointer.
        let status = unsafe { (self.api.map_buffer)(self.dpy, buffer, &mut pointer) };
        self.check(status, "vaMapBuffer")?;
        if pointer.is_null() {
            return Err(format!("{} vaMapBuffer returned NULL", self.node));
        }
        Ok(pointer.cast())
    }

    fn unmap(&self, buffer: Id) {
        // SAFETY: buffer was mapped by `map`.
        unsafe { (self.api.unmap_buffer)(self.dpy, buffer) };
    }

    fn sync(&self, surface: Id) -> Result<(), String> {
        // SAFETY: valid surface id.
        let status = unsafe { (self.api.sync_surface)(self.dpy, surface) };
        self.check(status, "vaSyncSurface")
    }

    fn derive_image(&self, surface: Id) -> Result<Image, String> {
        let mut image = Image::default();
        // SAFETY: valid surface id and out pointer.
        let status = unsafe { (self.api.derive_image)(self.dpy, surface, &mut image) };
        self.check(status, "vaDeriveImage")?;
        if image.format.fourcc != FOURCC_NV12 {
            self.destroy_image(image.image_id);
            return Err(format!("{} derived image is not NV12", self.node));
        }
        Ok(image)
    }

    fn create_nv12_image(&self, width: u32, height: u32) -> Result<Image, String> {
        let mut format = ImageFormat {
            fourcc: FOURCC_NV12,
            byte_order: 1,
            bits_per_pixel: 12,
            ..Default::default()
        };
        let mut image = Image::default();
        // SAFETY: valid display and out pointers.
        let status = unsafe {
            (self.api.create_image)(
                self.dpy,
                &mut format,
                width as c_int,
                height as c_int,
                &mut image,
            )
        };
        self.check(status, "vaCreateImage")?;
        Ok(image)
    }

    fn destroy_image(&self, image: Id) {
        // SAFETY: image id from derive/create.
        unsafe { (self.api.destroy_image)(self.dpy, image) };
    }

    /// Begin, render all `buffers`, end. The caller syncs.
    fn submit(&self, context: Id, target: Id, buffers: &mut [Id]) -> Result<(), String> {
        // SAFETY: valid ids; buffers outlive the calls.
        unsafe {
            self.check(
                (self.api.begin_picture)(self.dpy, context, target),
                "vaBeginPicture",
            )?;
            let render = (self.api.render_picture)(
                self.dpy,
                context,
                buffers.as_mut_ptr(),
                buffers.len() as c_int,
            );
            let end = (self.api.end_picture)(self.dpy, context);
            self.check(render, "vaRenderPicture")?;
            self.check(end, "vaEndPicture")
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: dpy and fd were created in `open` and are released once.
        unsafe {
            (self.api.terminate)(self.dpy);
            libc::close(self.fd);
        }
    }
}

/// Parameter buffers of one picture, destroyed when dropped.
struct Buffers<'a> {
    display: &'a Display,
    context: Id,
    ids: Vec<Id>,
}

impl<'a> Buffers<'a> {
    fn new(display: &'a Display, context: Id) -> Buffers<'a> {
        Buffers {
            display,
            context,
            ids: Vec::with_capacity(16),
        }
    }

    fn add<T>(&mut self, kind: c_int, value: &T) -> Result<(), String> {
        let id = self.display.create_buffer_raw(
            self.context,
            kind,
            std::mem::size_of::<T>(),
            (value as *const T).cast(),
        )?;
        self.ids.push(id);
        Ok(())
    }

    fn add_bytes(&mut self, kind: c_int, bytes: &[u8]) -> Result<(), String> {
        let id = self.display.create_buffer_raw(
            self.context,
            kind,
            bytes.len(),
            bytes.as_ptr().cast(),
        )?;
        self.ids.push(id);
        Ok(())
    }

    fn add_misc<T>(&mut self, misc_type: u32, value: &T) -> Result<(), String> {
        let mut bytes = Vec::with_capacity(4 + std::mem::size_of::<T>());
        bytes.extend_from_slice(&misc_type.to_ne_bytes());
        // SAFETY: T is a plain repr(C) struct; we copy its bytes.
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>())
        });
        self.add_bytes(BUFFER_ENC_MISC_PARAMETER, &bytes)
    }
}

impl Drop for Buffers<'_> {
    fn drop(&mut self) {
        for &id in &self.ids {
            // SAFETY: ids were created by this display.
            unsafe { (self.display.api.destroy_buffer)(self.display.dpy, id) };
        }
    }
}

fn device_paths() -> Vec<String> {
    if let Ok(device) = std::env::var("NIRUREMOTE_VAAPI_DEVICE") {
        let device = device.trim();
        if !device.is_empty() {
            return vec![if device.starts_with('/') {
                device.to_string()
            } else {
                format!("/dev/dri/{device}")
            }];
        }
    }
    (128..136)
        .map(|number| format!("/dev/dri/renderD{number}"))
        .filter(|path| std::path::Path::new(path).exists())
        .collect()
}

/// Open the first render node for which `make` succeeds.
fn first_device<T>(mut make: impl FnMut(Display) -> Result<T, String>) -> Result<T, String> {
    api()?;
    let mut errors = Vec::new();
    for path in device_paths() {
        match Display::open(&path).and_then(&mut make) {
            Ok(value) => return Ok(value),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        return Err("no DRM render node".into());
    }
    Err(errors.join("; "))
}

fn align16(value: u32) -> u32 {
    (value + 15) & !15
}

fn env_choice(name: &str) -> String {
    std::env::var(name).unwrap_or_default().to_ascii_lowercase()
}

/// How frames get into the encoder's input surface.
enum Upload {
    /// Map the surface itself (vaDeriveImage).
    Derive,
    /// Write a separate image and copy it in (vaPutImage).
    Put(Image),
}

pub struct Encoder {
    surfaces: Vec<Id>,
    config: Id,
    context: Id,
    coded: Id,
    upload: Upload,
    entrypoint: i32,
    width: u32,
    height: u32,
    surface_width: u32,
    surface_height: u32,
    params: StreamParams,
    sps: Vec<u8>,
    pps: Vec<u8>,
    packed: bool,
    packed_slice: bool,
    rate_control: u32,
    qp: QpControl,
    bitrate: u32,
    fps: u32,
    rate_dirty: bool,
    has_reference: bool,
    current: usize,
    frame_num: u32,
    frames_since_idr: u32,
    idr_pic_id: u16,
    // Declared last: dropped after `Drop for Encoder` released the rest.
    display: Display,
}

// The encoder is used from one thread at a time; libva handles are not
// tied to the creating thread.
unsafe impl Send for Encoder {}

const INPUT: usize = 0;

impl Encoder {
    pub fn open(width: u32, height: u32, bitrate: u32, fps: u32) -> Result<Encoder, String> {
        let width = (width + 1) & !1;
        let height = (height + 1) & !1;
        if width < 16 || height < 16 || width > 4096 || height > 4096 {
            return Err(format!("unsupported size {width}x{height}"));
        }
        first_device(|display| Encoder::with_display(display, width, height, bitrate, fps))
    }

    fn with_display(
        display: Display,
        width: u32,
        height: u32,
        bitrate: u32,
        fps: u32,
    ) -> Result<Encoder, String> {
        let (profile, entrypoint) = display
            .encode_profile()
            .ok_or_else(|| format!("{} ({}): no H.264 encoder", display.node, display.driver()))?;
        let values = display.attributes(
            profile,
            entrypoint,
            &[
                ATTRIB_RT_FORMAT,
                ATTRIB_RATE_CONTROL,
                ATTRIB_ENC_PACKED_HEADERS,
            ],
        );
        let supported = |value: u32, bit: u32| value != VA_ATTRIB_NOT_SUPPORTED && value & bit != 0;
        if !supported(values[0], RT_FORMAT_YUV420) {
            return Err(format!("{}: no 4:2:0 encode surfaces", display.node));
        }
        let rate_control = if supported(values[1], RC_VBR) {
            RC_VBR
        } else if supported(values[1], RC_CBR) {
            RC_CBR
        } else if supported(values[1], RC_CQP) {
            // Intel low-power encode without HuC firmware: constant QP per
            // frame, and we steer the QP ourselves (see `QpControl`).
            RC_CQP
        } else {
            return Err(format!(
                "{}: no usable rate control (VBR, CBR or CQP)",
                display.node
            ));
        };
        // Our own SPS/PPS and slice headers when the driver takes them
        // (Mesa writes neither a parameter set nor a proper NAL header
        // without them).
        let both = PACKED_HEADER_SEQUENCE | PACKED_HEADER_PICTURE;
        let packed = supported(values[2], both) && values[2] & both == both;
        let packed_slice = packed && values[2] & PACKED_HEADER_SLICE != 0;
        let mut attributes = vec![
            ConfigAttrib {
                kind: ATTRIB_RT_FORMAT,
                value: RT_FORMAT_YUV420,
            },
            ConfigAttrib {
                kind: ATTRIB_RATE_CONTROL,
                value: rate_control,
            },
        ];
        if packed {
            attributes.push(ConfigAttrib {
                kind: ATTRIB_ENC_PACKED_HEADERS,
                value: if packed_slice {
                    both | PACKED_HEADER_SLICE
                } else {
                    both
                },
            });
        }
        let config = display.create_config(profile, entrypoint, &mut attributes)?;
        let surface_width = align16(width);
        let surface_height = align16(height);
        let width_mbs = surface_width / 16;
        let height_mbs = surface_height / 16;
        let params = StreamParams {
            profile_idc: match profile {
                PROFILE_H264_HIGH => 100,
                PROFILE_H264_MAIN => 77,
                _ => 66,
            },
            level_idc: h264parse::level_for(width_mbs, height_mbs, fps),
            width_mbs,
            height_mbs,
            crop_right: surface_width - width,
            crop_bottom: surface_height - height,
            log2_max_frame_num: 8,
            cabac: profile != PROFILE_H264_CONSTRAINED_BASELINE,
            pic_init_qp: 26,
        };
        let mut encoder = Encoder {
            surfaces: Vec::new(),
            config,
            context: VA_INVALID_ID,
            coded: VA_INVALID_ID,
            upload: Upload::Derive,
            entrypoint,
            width,
            height,
            surface_width,
            surface_height,
            sps: h264parse::write_sps(&params),
            pps: h264parse::write_pps(&params),
            params,
            packed,
            packed_slice,
            rate_control,
            qp: QpControl::new(),
            bitrate: bitrate.max(100_000),
            fps: fps.clamp(1, 240),
            rate_dirty: true,
            has_reference: false,
            current: 0,
            frame_num: 0,
            frames_since_idr: 0,
            idr_pic_id: 0,
            display,
        };
        // Input surface plus two reconstructed pictures (current and
        // reference) used alternately.
        encoder.surfaces = encoder
            .display
            .create_surfaces(surface_width, surface_height, 3)?;
        encoder.context = encoder.display.create_context(
            config,
            surface_width,
            surface_height,
            &mut encoder.surfaces,
        )?;
        let coded_size = (surface_width * surface_height * 3 / 2).max(1 << 20) as usize;
        encoder.coded = encoder.display.create_buffer_raw(
            encoder.context,
            BUFFER_ENC_CODED,
            coded_size,
            std::ptr::null(),
        )?;
        encoder.upload = encoder.choose_upload()?;
        Ok(encoder)
    }

    fn choose_upload(&self) -> Result<Upload, String> {
        let wanted = env_choice("NIRUREMOTE_VAAPI_UPLOAD");
        if wanted != "put" {
            match self.display.derive_image(self.surfaces[INPUT]) {
                Ok(image) => {
                    self.display.destroy_image(image.image_id);
                    return Ok(Upload::Derive);
                }
                Err(error) if wanted == "derive" => return Err(error),
                Err(_) => {}
            }
        }
        let image = self
            .display
            .create_nv12_image(self.surface_width, self.surface_height)?;
        Ok(Upload::Put(image))
    }

    /// Copy the picture into the input surface, repeating the last row and
    /// column into the alignment padding.
    fn upload(&mut self, picture: &Yuv420) -> Result<(), String> {
        let input = self.surfaces[INPUT];
        let (image, derived) = match &self.upload {
            Upload::Derive => (self.display.derive_image(input)?, true),
            Upload::Put(image) => (*image, false),
        };
        let result = self.display.map(image.buf).map(|base| {
            // SAFETY: the mapping covers data_size bytes; the plane offsets
            // and pitches come from the driver for this image.
            let data = unsafe { std::slice::from_raw_parts_mut(base, image.data_size as usize) };
            write_nv12(
                picture,
                data,
                &image,
                self.surface_width,
                self.surface_height,
            );
            self.display.unmap(image.buf);
        });
        if derived {
            self.display.destroy_image(image.image_id);
        }
        result?;
        if !derived {
            // SAFETY: valid ids; whole-surface copy.
            let status = unsafe {
                (self.display.api.put_image)(
                    self.display.dpy,
                    input,
                    image.image_id,
                    0,
                    0,
                    self.surface_width,
                    self.surface_height,
                    0,
                    0,
                    self.surface_width,
                    self.surface_height,
                )
            };
            self.display.check(status, "vaPutImage")?;
        }
        Ok(())
    }

    fn rate_buffers(&self, buffers: &mut Buffers) -> Result<(), String> {
        if self.rate_control == RC_CQP {
            return Ok(());
        }
        let mut rate: EncMiscParameterRateControl = zeroed();
        rate.bits_per_second = self.bitrate;
        rate.target_percentage = 100;
        rate.window_size = 1000;
        rate.rc_flags = 1 << 1; // disable_frame_skip
        buffers.add_misc(MISC_RATE_CONTROL, &rate)?;
        let mut frame_rate: EncMiscParameterFrameRate = zeroed();
        frame_rate.framerate = self.fps;
        buffers.add_misc(MISC_FRAME_RATE, &frame_rate)?;
        let mut hrd: EncMiscParameterHrd = zeroed();
        hrd.buffer_size = self.bitrate / 2;
        hrd.initial_buffer_fullness = self.bitrate / 4;
        buffers.add_misc(MISC_HRD, &hrd)
    }

    fn sequence(&self) -> EncSequenceParameterBufferH264 {
        let p = &self.params;
        let mut seq: EncSequenceParameterBufferH264 = zeroed();
        seq.level_idc = p.level_idc;
        // No periodic intra pictures: we decide every picture's type.
        seq.intra_period = 0xffff;
        seq.intra_idr_period = 0xffff;
        seq.ip_period = 1;
        seq.bits_per_second = self.bitrate;
        seq.max_num_ref_frames = 1;
        seq.picture_width_in_mbs = p.width_mbs as u16;
        seq.picture_height_in_mbs = p.height_mbs as u16;
        seq.seq_fields = 1 // chroma_format_idc 4:2:0
            | 1 << 2 // frame_mbs_only_flag
            | 1 << 5 // direct_8x8_inference_flag
            | (p.log2_max_frame_num - 4) << 6
            | 2 << 10; // pic_order_cnt_type
        if p.crop_right != 0 || p.crop_bottom != 0 {
            seq.frame_cropping_flag = 1;
            seq.frame_crop_right_offset = p.crop_right / 2;
            seq.frame_crop_bottom_offset = p.crop_bottom / 2;
        }
        seq.num_units_in_tick = 1;
        seq.time_scale = self.fps * 2;
        seq
    }

    fn reconstructed(&self, index: usize, frame_num: u32, count: u32) -> PictureH264 {
        // POC type 2 without non-reference pictures: twice the number of
        // frames since the IDR.
        let poc = count.wrapping_mul(2) as i32;
        PictureH264 {
            picture_id: self.surfaces[1 + index],
            frame_idx: frame_num,
            flags: 0,
            top_field_order_cnt: poc,
            bottom_field_order_cnt: poc,
            reserved: [0; 4],
        }
    }

    fn encode_frame(&mut self, idr: bool) -> Result<Vec<u8>, String> {
        let max_frame_num = 1u32 << self.params.log2_max_frame_num;
        if idr {
            self.frame_num = 0;
            self.frames_since_idr = 0;
        }
        let mut buffers = Buffers::new(&self.display, self.context);
        if idr {
            buffers.add(BUFFER_ENC_SEQUENCE, &self.sequence())?;
        }
        if idr || self.rate_dirty {
            self.rate_buffers(&mut buffers)?;
        }
        let mut picture: EncPictureParameterBufferH264 = zeroed();
        picture.curr_pic = self.reconstructed(self.current, self.frame_num, self.frames_since_idr);
        picture.reference_frames = [PictureH264::INVALID; 16];
        let mut reference = PictureH264::INVALID;
        if !idr {
            let previous = (self.frame_num + max_frame_num - 1) % max_frame_num;
            reference = self.reconstructed(
                1 - self.current,
                previous,
                self.frames_since_idr.wrapping_sub(1),
            );
            reference.flags = PICTURE_SHORT_TERM;
            picture.reference_frames[0] = reference;
        }
        picture.coded_buf = self.coded;
        picture.frame_num = self.frame_num as u16;
        picture.pic_init_qp = self.params.pic_init_qp as u8;
        picture.pic_fields = idr as u32
            | 1 << 1 // reference_pic_flag
            | (self.params.cabac as u32) << 3
            | 1 << 9; // deblocking_filter_control_present_flag
        buffers.add(BUFFER_ENC_PICTURE, &picture)?;
        if idr && self.packed {
            for (kind, header) in [
                (PACKED_TYPE_SEQUENCE, &self.sps),
                (PACKED_TYPE_PICTURE, &self.pps),
            ] {
                let mut parameter: EncPackedHeaderParameterBuffer = zeroed();
                parameter.kind = kind;
                parameter.bit_length = header.len() as u32 * 8;
                parameter.has_emulation_bytes = 1;
                buffers.add(BUFFER_ENC_PACKED_HEADER_PARAMETER, &parameter)?;
                buffers.add_bytes(BUFFER_ENC_PACKED_HEADER_DATA, header)?;
            }
        }
        let mut slice: EncSliceParameterBufferH264 = zeroed();
        slice.num_macroblocks = self.params.width_mbs * self.params.height_mbs;
        slice.macroblock_info = VA_INVALID_ID;
        slice.slice_type = if idr { 2 } else { 0 };
        slice.idr_pic_id = self.idr_pic_id;
        let qp = if self.rate_control == RC_CQP {
            self.qp.value()
        } else {
            self.params.pic_init_qp
        };
        slice.slice_qp_delta = (qp as i32 - self.params.pic_init_qp as i32) as i8;
        if self.packed_slice {
            let (header, bits) = h264parse::write_slice_header(
                &self.params,
                idr,
                self.frame_num,
                self.idr_pic_id as u32,
                slice.slice_qp_delta as i32,
            );
            let mut parameter: EncPackedHeaderParameterBuffer = zeroed();
            parameter.kind = PACKED_TYPE_SLICE;
            parameter.bit_length = bits as u32;
            parameter.has_emulation_bytes = 1;
            buffers.add(BUFFER_ENC_PACKED_HEADER_PARAMETER, &parameter)?;
            buffers.add_bytes(BUFFER_ENC_PACKED_HEADER_DATA, &header)?;
        }
        slice.ref_pic_list0 = [PictureH264::INVALID; 32];
        slice.ref_pic_list1 = [PictureH264::INVALID; 32];
        if !idr {
            slice.ref_pic_list0[0] = reference;
        }
        buffers.add(BUFFER_ENC_SLICE, &slice)?;

        let input = self.surfaces[INPUT];
        self.display.submit(self.context, input, &mut buffers.ids)?;
        drop(buffers);
        self.display.sync(input)?;
        let data = self.read_coded()?;
        if self.rate_control == RC_CQP {
            self.qp.update(data.len(), self.bitrate, self.fps, idr);
        }

        self.rate_dirty = false;
        self.has_reference = true;
        self.current = 1 - self.current;
        self.frame_num = (self.frame_num + 1) % max_frame_num;
        self.frames_since_idr = self.frames_since_idr.wrapping_add(1);
        if idr {
            self.idr_pic_id = self.idr_pic_id.wrapping_add(1);
        }
        Ok(data)
    }

    fn read_coded(&self) -> Result<Vec<u8>, String> {
        let base = self.display.map(self.coded)?;
        let mut out = Vec::new();
        let mut overflow = false;
        let mut segment = base as *const CodedBufferSegment;
        // SAFETY: the driver hands back a NULL-terminated list of segments
        // that stays valid while the buffer is mapped.
        unsafe {
            while !segment.is_null() {
                let current = &*segment;
                overflow |= current.status & CODED_SLICE_OVERFLOW != 0;
                if !current.buf.is_null() && current.size > 0 {
                    out.extend_from_slice(std::slice::from_raw_parts(
                        current.buf as *const u8,
                        current.size as usize,
                    ));
                }
                segment = current.next as *const CodedBufferSegment;
            }
        }
        self.display.unmap(self.coded);
        if overflow {
            return Err("VA-API coded buffer overflow".into());
        }
        Ok(out)
    }
}

/// Frame-level rate control for drivers that only offer constant QP:
/// move the QP towards the per-frame bit budget, by at most a little per
/// frame. Static desktop frames are tiny, so the QP drifts down and the
/// picture sharpens; a busy frame pushes it back up.
struct QpControl {
    qp: f32,
}

const QP_MIN: f32 = 20.0;
const QP_MAX: f32 = 44.0;

impl QpControl {
    fn new() -> QpControl {
        QpControl { qp: 30.0 }
    }

    fn value(&self) -> u32 {
        self.qp.round() as u32
    }

    fn update(&mut self, bytes: usize, bitrate: u32, fps: u32, idr: bool) {
        let budget = bitrate as f32 / fps.max(1) as f32;
        // An intra picture is expected to cost several P frames.
        let budget = if idr { budget * 6.0 } else { budget };
        let ratio = (bytes as f32 * 8.0 / budget).max(1e-3);
        // 6 QP steps halve the size; correct half the error per frame.
        let step = (3.0 * ratio.log2()).clamp(-1.0, 3.0);
        self.qp = (self.qp + step).clamp(QP_MIN, QP_MAX);
    }
}

/// Write `picture` as NV12 into a mapped image, padding to the surface size.
fn write_nv12(picture: &Yuv420, data: &mut [u8], image: &Image, width: u32, height: u32) {
    let (w, h) = (picture.width as usize, picture.height as usize);
    let (sw, sh) = (width as usize, height as usize);
    let (y_pitch, uv_pitch) = (image.pitches[0] as usize, image.pitches[1] as usize);
    let (y_offset, uv_offset) = (image.offsets[0] as usize, image.offsets[1] as usize);
    let mut row = vec![0u8; sw];
    for line in 0..sh {
        let source = &picture.y[line.min(h - 1) * w..][..w];
        row[..w].copy_from_slice(source);
        let edge = source[w - 1];
        row[w..].fill(edge);
        data[y_offset + line * y_pitch..][..sw].copy_from_slice(&row);
    }
    let half = w / 2;
    for line in 0..sh / 2 {
        let source_line = line.min(h / 2 - 1) * half;
        let u = &picture.u[source_line..][..half];
        let v = &picture.v[source_line..][..half];
        for column in 0..sw / 2 {
            let index = column.min(half - 1);
            row[column * 2] = u[index];
            row[column * 2 + 1] = v[index];
        }
        data[uv_offset + line * uv_pitch..][..sw].copy_from_slice(&row);
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let d = &self.display;
        // SAFETY: every id below was created on this display (or is
        // VA_INVALID_ID, which the driver rejects harmlessly).
        unsafe {
            if let Upload::Put(image) = &self.upload {
                (d.api.destroy_image)(d.dpy, image.image_id);
            }
            if self.coded != VA_INVALID_ID {
                (d.api.destroy_buffer)(d.dpy, self.coded);
            }
            if self.context != VA_INVALID_ID {
                (d.api.destroy_context)(d.dpy, self.context);
            }
            if !self.surfaces.is_empty() {
                (d.api.destroy_surfaces)(
                    d.dpy,
                    self.surfaces.as_mut_ptr(),
                    self.surfaces.len() as c_int,
                );
            }
            (d.api.destroy_config)(d.dpy, self.config);
        }
    }
}

impl VideoEncoder for Encoder {
    fn name(&self) -> String {
        let kind = if self.entrypoint == ENTRYPOINT_ENC_SLICE_LP {
            "lp"
        } else {
            "slice"
        };
        let rate = match self.rate_control {
            RC_VBR => "vbr",
            RC_CBR => "cbr",
            _ => "cqp",
        };
        format!(
            "vaapi-h264 ({} {} {kind} {rate})",
            self.display.node,
            self.display.driver()
        )
    }

    fn encode(&mut self, picture: &Yuv420, force_key: bool) -> Result<Encoded, String> {
        if picture.width != self.width || picture.height != self.height {
            return Err(format!(
                "picture is {}x{}, encoder {}x{}",
                picture.width, picture.height, self.width, self.height
            ));
        }
        let idr = force_key || !self.has_reference;
        self.upload(picture)?;
        let mut data = self.encode_frame(idr)?;
        if idr && !h264parse::nal_types(&data).contains(&7) {
            // The driver wrote no SPS/PPS: put ours in front.
            let mut with_headers = Vec::with_capacity(self.sps.len() + self.pps.len() + data.len());
            with_headers.extend_from_slice(&self.sps);
            with_headers.extend_from_slice(&self.pps);
            with_headers.append(&mut data);
            data = with_headers;
        }
        Ok(Encoded { data, key: idr })
    }

    fn set_rate(&mut self, bitrate: u32, fps: u32) {
        let bitrate = bitrate.max(100_000);
        let fps = fps.clamp(1, 240);
        if bitrate != self.bitrate || fps != self.fps {
            self.bitrate = bitrate;
            self.fps = fps;
            self.rate_dirty = true;
        }
    }
}

/// How decoded pictures are read back.
enum Readback {
    /// Map the surface (vaDeriveImage).
    Derive,
    /// vaGetImage into our own image (a copy by the driver).
    Get(Image),
}

pub struct Decoder {
    config: Id,
    context: Id,
    surfaces: Vec<Id>,
    /// Width and height in macroblocks of the current surfaces.
    size_mbs: (u32, u32),
    readback: Option<Readback>,
    sps: Vec<Option<Sps>>,
    pps: Vec<Option<Pps>>,
    dpb: Dpb,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
    out_size: (u32, u32),
    display: Display,
}

unsafe impl Send for Decoder {}

struct Slice<'a> {
    header: SliceHeader,
    pps: Pps,
    sps: Sps,
    nal: &'a [u8],
}

impl Decoder {
    pub fn open(width: u32, height: u32) -> Result<Decoder, String> {
        let width = align16(width.max(16));
        let height = align16(height.max(16));
        if width > 4096 || height > 4096 {
            return Err(format!("unsupported size {width}x{height}"));
        }
        first_device(|display| {
            let profile = display.decode_profile().ok_or_else(|| {
                format!("{} ({}): no H.264 decoder", display.node, display.driver())
            })?;
            let mut attributes = [ConfigAttrib {
                kind: ATTRIB_RT_FORMAT,
                value: RT_FORMAT_YUV420,
            }];
            let config = display.create_config(profile, ENTRYPOINT_VLD, &mut attributes)?;
            let mut decoder = Decoder {
                config,
                context: VA_INVALID_ID,
                surfaces: Vec::new(),
                size_mbs: (0, 0),
                readback: None,
                sps: vec![None; 32],
                pps: vec![None; 256],
                dpb: Dpb::default(),
                y: Vec::new(),
                u: Vec::new(),
                v: Vec::new(),
                out_size: (0, 0),
                display,
            };
            // Create surfaces for the expected size now so an unusable
            // device fails here rather than on the first frame.
            decoder.prepare(width / 16, height / 16, 6)?;
            Ok(decoder)
        })
    }

    fn release_surfaces(&mut self) {
        let d = &self.display;
        // SAFETY: ids created on this display, released once.
        unsafe {
            if let Some(Readback::Get(image)) = &self.readback {
                (d.api.destroy_image)(d.dpy, image.image_id);
            }
            if self.context != VA_INVALID_ID {
                (d.api.destroy_context)(d.dpy, self.context);
            }
            if !self.surfaces.is_empty() {
                (d.api.destroy_surfaces)(
                    d.dpy,
                    self.surfaces.as_mut_ptr(),
                    self.surfaces.len() as c_int,
                );
            }
        }
        self.readback = None;
        self.context = VA_INVALID_ID;
        self.surfaces.clear();
        self.size_mbs = (0, 0);
    }

    /// Make sure surfaces of this size and count exist.
    fn prepare(&mut self, width_mbs: u32, height_mbs: u32, count: usize) -> Result<(), String> {
        if self.size_mbs == (width_mbs, height_mbs) && self.surfaces.len() >= count {
            return Ok(());
        }
        self.release_surfaces();
        self.dpb.clear();
        let (width, height) = (width_mbs * 16, height_mbs * 16);
        self.surfaces = self.display.create_surfaces(width, height, count)?;
        self.size_mbs = (width_mbs, height_mbs);
        self.context =
            self.display
                .create_context(self.config, width, height, &mut self.surfaces)?;
        // Mapping the surface measured a little faster than vaGetImage on
        // both iHD and radeonsi; vaGetImage is the fallback.
        let wanted = env_choice("NIRUREMOTE_VAAPI_READBACK");
        let derived = if wanted == "get" {
            None
        } else {
            self.display.derive_image(self.surfaces[0]).ok()
        };
        self.readback = Some(match derived {
            Some(image) => {
                self.display.destroy_image(image.image_id);
                Readback::Derive
            }
            None => Readback::Get(self.display.create_nv12_image(width, height)?),
        });
        Ok(())
    }

    fn picture(&self, pic: &RefPic) -> PictureH264 {
        PictureH264 {
            picture_id: self.surfaces[pic.slot],
            frame_idx: if pic.long_term {
                pic.long_term_idx
            } else {
                pic.frame_num
            },
            flags: if pic.long_term {
                PICTURE_LONG_TERM
            } else {
                PICTURE_SHORT_TERM
            },
            top_field_order_cnt: pic.poc,
            bottom_field_order_cnt: pic.poc,
            reserved: [0; 4],
        }
    }

    /// Decode one picture made of `slices`; false when it was skipped
    /// (waiting for the first IDR).
    fn decode_picture(&mut self, slices: &[Slice]) -> Result<bool, String> {
        let first = &slices[0];
        let (h, sps, pps) = (&first.header, &first.sps, &first.pps);
        if h.idr {
            let count = (sps.max_num_ref_frames.clamp(1, 16) + 2) as usize;
            self.prepare(sps.width_mbs, sps.height_mbs, count)?;
        } else if !self.dpb.ready() {
            return Ok(false);
        } else if self.size_mbs != (sps.width_mbs, sps.height_mbs) {
            return Err("H.264 picture size changed without an IDR".into());
        }
        let poc = self.dpb.poc(h, sps);
        let references: Vec<RefPic> = if h.idr {
            Vec::new()
        } else {
            self.dpb.refs.clone()
        };
        let slot = (0..self.surfaces.len())
            .find(|slot| !references.iter().any(|pic| pic.slot == *slot))
            .ok_or("H.264 stream uses more references than announced")?;
        let target = self.surfaces[slot];

        let mut picture: PictureParameterBufferH264 = zeroed();
        picture.curr_pic = PictureH264 {
            picture_id: target,
            frame_idx: h.frame_num,
            flags: 0,
            top_field_order_cnt: poc.0,
            bottom_field_order_cnt: poc.1,
            reserved: [0; 4],
        };
        picture.reference_frames = [PictureH264::INVALID; 16];
        for (entry, pic) in picture.reference_frames.iter_mut().zip(&references) {
            *entry = self.picture(pic);
        }
        picture.picture_width_in_mbs_minus1 = (sps.width_mbs - 1) as u16;
        picture.picture_height_in_mbs_minus1 = (sps.height_mbs - 1) as u16;
        picture.num_ref_frames = sps.max_num_ref_frames as u8;
        picture.seq_fields = sps.chroma_format_idc
            | (sps.gaps_allowed as u32) << 3
            | (sps.frame_mbs_only as u32) << 4
            | (sps.direct_8x8_inference as u32) << 6
            | ((sps.level_idc >= 31) as u32) << 7
            | (sps.log2_max_frame_num - 4) << 8
            | sps.poc_type << 12
            | sps.log2_max_poc_lsb.saturating_sub(4) << 14
            | (sps.delta_pic_order_always_zero as u32) << 18;
        picture.pic_init_qp_minus26 = pps.pic_init_qp_minus26 as i8;
        picture.pic_init_qs_minus26 = pps.pic_init_qs_minus26 as i8;
        picture.chroma_qp_index_offset = pps.chroma_qp_index_offset as i8;
        picture.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset as i8;
        picture.pic_fields = pps.entropy_coding_mode as u32
            | (pps.weighted_pred as u32) << 1
            | pps.weighted_bipred_idc << 2
            | (pps.transform_8x8_mode as u32) << 4
            | (pps.constrained_intra_pred as u32) << 6
            | (pps.bottom_field_pic_order_present as u32) << 7
            | (pps.deblocking_filter_control_present as u32) << 8
            | (pps.redundant_pic_cnt_present as u32) << 9
            | ((h.nal_ref_idc != 0) as u32) << 10;
        picture.frame_num = h.frame_num as u16;

        let mut matrix: IqMatrixBufferH264 = zeroed();
        matrix.scaling_list_4x4 = [[16; 16]; 6];
        matrix.scaling_list_8x8 = [[16; 64]; 2];

        let mut buffers = Buffers::new(&self.display, self.context);
        buffers.add(BUFFER_PICTURE_PARAMETER, &picture)?;
        buffers.add(BUFFER_IQ_MATRIX, &matrix)?;
        for slice in slices {
            let parameters = self.slice_parameters(slice)?;
            buffers.add(BUFFER_SLICE_PARAMETER, &*parameters)?;
            buffers.add_bytes(BUFFER_SLICE_DATA, slice.nal)?;
        }
        self.display
            .submit(self.context, target, &mut buffers.ids)?;
        drop(buffers);
        self.display.sync(target)?;
        self.dpb.finish(h, sps, slot, poc);
        self.read_back(target, sps)?;
        Ok(true)
    }

    fn slice_parameters(&self, slice: &Slice) -> Result<Box<SliceParameterBufferH264>, String> {
        let h = &slice.header;
        let mut p: Box<SliceParameterBufferH264> = Box::new(zeroed());
        p.slice_data_size = slice.nal.len() as u32;
        p.slice_data_bit_offset = h.header_bits as u16;
        p.first_mb_in_slice = h.first_mb as u16;
        p.slice_type = h.slice_type as u8;
        p.cabac_init_idc = h.cabac_init_idc as u8;
        p.slice_qp_delta = h.slice_qp_delta as i8;
        p.disable_deblocking_filter_idc = h.disable_deblocking_filter_idc as u8;
        p.slice_alpha_c0_offset_div2 = h.slice_alpha_c0_offset_div2 as i8;
        p.slice_beta_offset_div2 = h.slice_beta_offset_div2 as i8;
        p.ref_pic_list0 = [PictureH264::INVALID; 32];
        p.ref_pic_list1 = [PictureH264::INVALID; 32];
        if h.slice_type == 0 {
            let list = self.dpb.list0(h, &slice.sps)?;
            if list.is_empty() {
                return Err("H.264 P slice without a reference picture".into());
            }
            p.num_ref_idx_l0_active_minus1 = h.num_ref_idx_l0_active_minus1 as u8;
            for (entry, pic) in p.ref_pic_list0.iter_mut().zip(&list) {
                *entry = self.picture(pic);
            }
            if let Some(w) = &h.weights {
                p.luma_log2_weight_denom = w.luma_log2_denom as u8;
                p.chroma_log2_weight_denom = w.chroma_log2_denom as u8;
                p.luma_weight_l0_flag = w.luma_flag as u8;
                p.chroma_weight_l0_flag = w.chroma_flag as u8;
                for (index, &(weight, offset)) in w.luma.iter().enumerate().take(32) {
                    p.luma_weight_l0[index] = weight as i16;
                    p.luma_offset_l0[index] = offset as i16;
                }
                for (index, chroma) in w.chroma.iter().enumerate().take(32) {
                    for (component, &(weight, offset)) in chroma.iter().enumerate() {
                        p.chroma_weight_l0[index][component] = weight as i16;
                        p.chroma_offset_l0[index][component] = offset as i16;
                    }
                }
            }
        }
        Ok(p)
    }

    fn read_back(&mut self, surface: Id, sps: &Sps) -> Result<(), String> {
        let (width, height) = (sps.width() as usize, sps.height() as usize);
        let (left, top) = (sps.crop[0] as usize, sps.crop[2] as usize);
        let (image, derived) = match &self.readback {
            Some(Readback::Get(image)) => {
                let (w, h) = (self.size_mbs.0 * 16, self.size_mbs.1 * 16);
                // SAFETY: valid surface and image of the surface's size.
                let status = unsafe {
                    (self.display.api.get_image)(
                        self.display.dpy,
                        surface,
                        0,
                        0,
                        w,
                        h,
                        image.image_id,
                    )
                };
                self.display.check(status, "vaGetImage")?;
                (*image, false)
            }
            _ => (self.display.derive_image(surface)?, true),
        };
        self.y.resize(width * height, 0);
        self.u.resize(width * height / 4, 0);
        self.v.resize(width * height / 4, 0);
        let result = self.display.map(image.buf).map(|base| {
            // SAFETY: the mapping covers data_size bytes of this image.
            let data = unsafe { std::slice::from_raw_parts(base, image.data_size as usize) };
            let (y_pitch, uv_pitch) = (image.pitches[0] as usize, image.pitches[1] as usize);
            let (y_offset, uv_offset) = (image.offsets[0] as usize, image.offsets[1] as usize);
            for row in 0..height {
                let start = y_offset + (row + top) * y_pitch + left;
                self.y[row * width..][..width].copy_from_slice(&data[start..][..width]);
            }
            let half = width / 2;
            for row in 0..height / 2 {
                let start = uv_offset + (row + top / 2) * uv_pitch + left;
                let source = &data[start..][..width];
                let u = &mut self.u[row * half..][..half];
                let v = &mut self.v[row * half..][..half];
                for (column, pair) in source.chunks_exact(2).enumerate() {
                    u[column] = pair[0];
                    v[column] = pair[1];
                }
            }
            self.display.unmap(image.buf);
        });
        if derived {
            self.display.destroy_image(image.image_id);
        }
        result?;
        self.out_size = (width as u32, height as u32);
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.release_surfaces();
        // SAFETY: config created on this display.
        unsafe { (self.display.api.destroy_config)(self.display.dpy, self.config) };
    }
}

impl VideoDecoder for Decoder {
    fn name(&self) -> String {
        format!(
            "vaapi-h264 ({} {})",
            self.display.node,
            self.display.driver()
        )
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<Planes<'_>>, String> {
        let mut slices: Vec<Slice> = Vec::new();
        let mut produced = false;
        for nal in h264parse::split_annexb(data) {
            match nal[0] & 0x1f {
                7 => {
                    let sps = h264parse::parse_sps(&h264parse::unescape(&nal[1..], usize::MAX))?;
                    let id = sps.id as usize;
                    self.sps[id] = Some(sps);
                }
                8 => {
                    let pps = h264parse::parse_pps(&h264parse::unescape(&nal[1..], usize::MAX))?;
                    let id = pps.id as usize;
                    self.pps[id] = Some(pps);
                }
                1 | 5 => {
                    let (header, pps, sps) = h264parse::parse_slice_header(
                        nal,
                        |id| self.pps.get(id as usize).cloned().flatten(),
                        |id| self.sps.get(id as usize).cloned().flatten(),
                    )?;
                    if header.first_mb == 0 && !slices.is_empty() {
                        produced |= self.decode_picture(&slices)?;
                        slices.clear();
                    }
                    slices.push(Slice {
                        header,
                        pps,
                        sps,
                        nal,
                    });
                }
                _ => {}
            }
        }
        if !slices.is_empty() {
            produced |= self.decode_picture(&slices)?;
        }
        if !produced {
            return Ok(None);
        }
        let (width, height) = self.out_size;
        Ok(Some(Planes {
            width,
            height,
            y: &self.y,
            u: &self.u,
            v: &self.v,
            y_stride: width as usize,
            uv_stride: width as usize / 2,
        }))
    }
}

/// One line per usable device, e.g.
/// `renderD129 radeonsi: encode h264 (EncSlice), decode h264`.
pub fn probe() -> Result<String, String> {
    api()?;
    let mut lines = Vec::new();
    let mut errors = Vec::new();
    for path in device_paths() {
        let display = match Display::open(&path) {
            Ok(display) => display,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        let mut parts = Vec::new();
        if let Some((_, entrypoint)) = display.encode_profile() {
            let kind = if entrypoint == ENTRYPOINT_ENC_SLICE_LP {
                "EncSliceLP"
            } else {
                "EncSlice"
            };
            parts.push(format!("encode h264 ({kind})"));
        }
        if display.decode_profile().is_some() {
            parts.push("decode h264".to_string());
        }
        if parts.is_empty() {
            parts.push("no h264".to_string());
        }
        lines.push(format!(
            "{} {}: {}",
            display.node,
            display.driver(),
            parts.join(", ")
        ));
    }
    if lines.is_empty() {
        if errors.is_empty() {
            return Err("no DRM render node".into());
        }
        return Err(errors.join("; "));
    }
    Ok(lines.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::soft;
    use std::mem::size_of;
    use std::time::{Duration, Instant};

    #[test]
    fn struct_sizes_match_libva_2_22() {
        // Values printed by a C program built against the libva 2.22
        // headers on x86_64 (sizeof).
        assert_eq!(size_of::<ConfigAttrib>(), 8);
        assert_eq!(size_of::<ImageFormat>(), 48);
        assert_eq!(size_of::<Image>(), 120);
        assert_eq!(size_of::<CodedBufferSegment>(), 48);
        assert_eq!(size_of::<PictureH264>(), 36);
        assert_eq!(size_of::<PictureParameterBufferH264>(), 672);
        assert_eq!(size_of::<IqMatrixBufferH264>(), 240);
        assert_eq!(size_of::<SliceParameterBufferH264>(), 3128);
        assert_eq!(size_of::<EncSequenceParameterBufferH264>(), 1132);
        assert_eq!(size_of::<EncPictureParameterBufferH264>(), 648);
        assert_eq!(size_of::<EncSliceParameterBufferH264>(), 3140);
        assert_eq!(size_of::<EncMiscParameterRateControl>(), 60);
        assert_eq!(size_of::<EncMiscParameterFrameRate>(), 24);
        assert_eq!(size_of::<EncMiscParameterHrd>(), 24);
        assert_eq!(size_of::<EncPackedHeaderParameterBuffer>(), 28);
    }

    #[test]
    fn struct_offsets_match_libva_2_22() {
        use std::mem::offset_of;
        assert_eq!(offset_of!(PictureParameterBufferH264, seq_fields), 620);
        assert_eq!(offset_of!(PictureParameterBufferH264, pic_fields), 632);
        assert_eq!(offset_of!(PictureParameterBufferH264, frame_num), 636);
        assert_eq!(offset_of!(SliceParameterBufferH264, ref_pic_list0), 28);
        assert_eq!(offset_of!(SliceParameterBufferH264, luma_weight_l0), 2336);
        assert_eq!(
            offset_of!(SliceParameterBufferH264, chroma_weight_l0_flag),
            2464
        );
        assert_eq!(offset_of!(SliceParameterBufferH264, chroma_weight_l1), 2854);
        assert_eq!(offset_of!(EncSequenceParameterBufferH264, seq_fields), 28);
        assert_eq!(
            offset_of!(EncSequenceParameterBufferH264, offset_for_non_ref_pic),
            36
        );
        assert_eq!(
            offset_of!(EncSequenceParameterBufferH264, frame_cropping_flag),
            1068
        );
        assert_eq!(
            offset_of!(EncSequenceParameterBufferH264, frame_crop_left_offset),
            1072
        );
        assert_eq!(offset_of!(EncSequenceParameterBufferH264, vui_fields), 1092);
        assert_eq!(offset_of!(EncSequenceParameterBufferH264, sar_width), 1100);
        assert_eq!(offset_of!(EncSequenceParameterBufferH264, time_scale), 1112);
        assert_eq!(offset_of!(EncPictureParameterBufferH264, coded_buf), 612);
        assert_eq!(offset_of!(EncPictureParameterBufferH264, frame_num), 620);
        assert_eq!(offset_of!(EncPictureParameterBufferH264, pic_init_qp), 622);
        assert_eq!(offset_of!(EncPictureParameterBufferH264, pic_fields), 628);
        assert_eq!(offset_of!(EncSliceParameterBufferH264, idr_pic_id), 14);
        assert_eq!(
            offset_of!(EncSliceParameterBufferH264, delta_pic_order_cnt_bottom),
            20
        );
        assert_eq!(offset_of!(EncSliceParameterBufferH264, ref_pic_list0), 36);
        assert_eq!(
            offset_of!(EncSliceParameterBufferH264, luma_weight_l0),
            2344
        );
        assert_eq!(
            offset_of!(EncSliceParameterBufferH264, chroma_weight_l0_flag),
            2472
        );
        assert_eq!(
            offset_of!(EncSliceParameterBufferH264, cabac_init_idc),
            3118
        );
        assert_eq!(offset_of!(Image, buf), 52);
        assert_eq!(offset_of!(Image, pitches), 68);
        assert_eq!(offset_of!(Image, offsets), 80);
        assert_eq!(
            offset_of!(EncPackedHeaderParameterBuffer, has_emulation_bytes),
            8
        );
    }

    #[test]
    fn missing_device_is_an_error_not_a_panic() {
        // A path that cannot exist: open must fail cleanly.
        let error = Display::open("/nonexistent/renderD999").err();
        assert!(error.is_some());
    }

    /// A moving pattern with smooth and sharp parts.
    fn pattern(width: u32, height: u32, frame: u32) -> Yuv420 {
        let mut picture = Yuv420::new(width, height);
        let (w, h) = (picture.width as usize, picture.height as usize);
        let shift = frame as usize * 6;
        for y in 0..h {
            for x in 0..w {
                let block = ((x + shift) / 64 + y / 64) % 2 == 0;
                let ramp = ((x + y + shift) % 256) as u32 * 150 / 256;
                picture.y[y * w + x] = if block { 40 + ramp as u8 } else { 200 };
            }
        }
        for y in 0..h / 2 {
            for x in 0..w / 2 {
                picture.u[y * w / 2 + x] = (96 + (x + shift / 2) % 64) as u8;
                picture.v[y * w / 2 + x] = (160 - (y % 64)) as u8;
            }
        }
        picture
    }

    /// The pattern plus fresh noise every frame, so P frames cost bits.
    fn noisy(width: u32, height: u32, frame: u32) -> Yuv420 {
        let mut picture = pattern(width, height, frame);
        let mut state = 0x9e37_79b9u32.wrapping_mul(frame + 1);
        for value in picture.y.iter_mut() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *value = value.saturating_add((state >> 27) as u8);
        }
        picture
    }

    fn luma_difference(source: &Yuv420, planes: &Planes) -> f64 {
        assert_eq!((planes.width, planes.height), (source.width, source.height));
        let w = source.width as usize;
        let mut sum = 0u64;
        for y in 0..source.height as usize {
            for x in 0..w {
                let a = source.y[y * w + x] as i64;
                let b = planes.y[y * planes.y_stride + x] as i64;
                sum += (a - b).unsigned_abs();
            }
        }
        sum as f64 / (w * source.height as usize) as f64
    }

    fn encoder_or_skip(width: u32, height: u32, bitrate: u32) -> Option<Encoder> {
        match Encoder::open(width, height, bitrate, 30) {
            Ok(encoder) => Some(encoder),
            Err(error) => {
                eprintln!("note: no VA-API H.264 encoder, test skipped ({error})");
                None
            }
        }
    }

    fn decoder_or_skip(width: u32, height: u32) -> Option<Decoder> {
        match Decoder::open(width, height) {
            Ok(decoder) => Some(decoder),
            Err(error) => {
                eprintln!("note: no VA-API H.264 decoder, test skipped ({error})");
                None
            }
        }
    }

    const SIZES: [(u32, u32); 2] = [(1920, 1080), (1366, 768)];
    const TOLERANCE: f64 = 4.0;

    #[test]
    fn vaapi_encode_decodes_with_vaapi_and_openh264() {
        eprintln!("probe: {:?}", probe());
        for (width, height) in SIZES {
            let Some(mut encoder) = encoder_or_skip(width, height, 20_000_000) else {
                return;
            };
            eprintln!("{}x{height}: {}", width, encoder.name());
            let mut hardware = Decoder::open(width, height).ok();
            let mut software = soft::Decoder::new().unwrap();
            for frame in 0..40u32 {
                let picture = pattern(width, height, frame);
                if frame == 20 {
                    encoder.set_rate(8_000_000, 60);
                }
                let encoded = encoder.encode(&picture, frame == 30).unwrap();
                let types = h264parse::nal_types(&encoded.data);
                let key = frame == 0 || frame == 30;
                assert_eq!(encoded.key, key, "frame {frame}");
                assert_eq!(types.contains(&5), key, "frame {frame}: {types:?}");
                if key {
                    assert!(types.starts_with(&[7, 8]), "frame {frame}: {types:?}");
                } else {
                    assert!(types.contains(&1), "frame {frame}: {types:?}");
                }
                let planes = software
                    .decode(&encoded.data)
                    .unwrap()
                    .expect("openh264 picture");
                let difference = luma_difference(&picture, &planes);
                assert!(
                    difference < TOLERANCE,
                    "openh264 frame {frame}: {difference}"
                );
                if let Some(decoder) = hardware.as_mut() {
                    let planes = decoder
                        .decode(&encoded.data)
                        .unwrap()
                        .expect("vaapi picture");
                    let difference = luma_difference(&picture, &planes);
                    assert!(difference < TOLERANCE, "vaapi frame {frame}: {difference}");
                }
            }
        }
    }

    #[test]
    fn set_rate_changes_the_size_without_a_key_frame() {
        let (width, height) = (1280, 720);
        let Some(mut encoder) = encoder_or_skip(width, height, 16_000_000) else {
            return;
        };
        let mut sizes = Vec::new();
        for frame in 0..120u32 {
            if frame == 60 {
                encoder.set_rate(1_500_000, 30);
            }
            let encoded = encoder.encode(&noisy(width, height, frame), false).unwrap();
            assert_eq!(encoded.key, frame == 0, "frame {frame}");
            assert_eq!(
                h264parse::nal_types(&encoded.data).contains(&5),
                frame == 0,
                "frame {frame}"
            );
            sizes.push(encoded.data.len());
        }
        let high: usize = sizes[30..60].iter().sum::<usize>() / 30;
        let low: usize = sizes[90..].iter().sum::<usize>() / 30;
        eprintln!("{}: {high} -> {low} bytes per frame", encoder.name());
        assert!(low * 2 < high, "{high} -> {low}");
    }

    #[test]
    fn openh264_stream_decodes_with_vaapi() {
        for (width, height) in SIZES {
            let Some(mut decoder) = decoder_or_skip(width, height) else {
                return;
            };
            eprintln!("{}x{height}: {}", width, decoder.name());
            let mut encoder = soft::Encoder::new(width, height, 20_000_000, 30).unwrap();
            for frame in 0..40u32 {
                let picture = pattern(width, height, frame);
                let encoded = encoder.encode(&picture, frame == 25).unwrap();
                let planes = decoder.decode(&encoded.data).unwrap().expect("picture");
                let difference = luma_difference(&picture, &planes);
                assert!(difference < TOLERANCE, "frame {frame}: {difference}");
            }
        }
    }

    #[test]
    fn decoder_waits_for_a_key_frame() {
        let Some(mut decoder) = decoder_or_skip(320, 240) else {
            return;
        };
        let mut encoder = soft::Encoder::new(320, 240, 1_000_000, 30).unwrap();
        let first = encoder.encode(&pattern(320, 240, 0), true).unwrap();
        let second = encoder.encode(&pattern(320, 240, 1), false).unwrap();
        // Parameter sets first, then a P frame without its IDR.
        let headers: Vec<u8> = h264parse::split_annexb(&first.data)
            .into_iter()
            .filter(|nal| matches!(nal[0] & 0x1f, 7 | 8))
            .flat_map(|nal| [&[0u8, 0, 0, 1][..], nal].concat())
            .collect();
        assert!(decoder.decode(&headers).unwrap().is_none());
        assert!(decoder.decode(&second.data).unwrap().is_none());
        assert!(decoder.decode(&first.data).unwrap().is_some());
    }

    fn cpu_time() -> Duration {
        let mut usage: libc::rusage = zeroed();
        // SAFETY: plain getrusage into a local struct.
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
        Duration::from_micros(micros(usage.ru_utime) + micros(usage.ru_stime))
    }

    /// Timings for the report: `cargo test --release -- --ignored
    /// --test-threads=1 --nocapture bench`.
    #[test]
    #[ignore]
    fn bench_1080p() {
        const FRAMES: u32 = 300;
        let (width, height) = (1920, 1080);
        let pictures: Vec<Yuv420> = (0..30).map(|frame| noisy(width, height, frame)).collect();
        let mut streams: Vec<(String, Vec<Vec<u8>>)> = Vec::new();
        let encoders: Vec<Box<dyn VideoEncoder>> = {
            let mut list: Vec<Box<dyn VideoEncoder>> = vec![Box::new(
                soft::Encoder::new(width, height, 8_000_000, 60).unwrap(),
            )];
            if let Ok(encoder) = Encoder::open(width, height, 8_000_000, 60) {
                list.push(Box::new(encoder));
            }
            list
        };
        for mut encoder in encoders {
            let (wall, cpu) = (Instant::now(), cpu_time());
            let mut stream = Vec::new();
            let mut bytes = 0usize;
            for frame in 0..FRAMES {
                let encoded = encoder
                    .encode(&pictures[frame as usize % 30], frame == 0)
                    .unwrap();
                bytes += encoded.data.len();
                stream.push(encoded.data);
            }
            let (wall, cpu) = (wall.elapsed(), cpu_time() - cpu);
            eprintln!(
                "encode {}: {:.2} ms/frame, cpu {:.2} s for {FRAMES} frames, {} kB/frame",
                encoder.name(),
                wall.as_secs_f64() * 1000.0 / FRAMES as f64,
                cpu.as_secs_f64(),
                bytes / FRAMES as usize / 1000
            );
            streams.push((encoder.name(), stream));
        }
        for (source, stream) in &streams {
            let mut decoders: Vec<Box<dyn VideoDecoder>> =
                vec![Box::new(soft::Decoder::new().unwrap())];
            if let Ok(decoder) = Decoder::open(width, height) {
                decoders.push(Box::new(decoder));
            }
            for mut decoder in decoders {
                let (wall, cpu) = (Instant::now(), cpu_time());
                for data in stream {
                    decoder.decode(data).unwrap().expect("picture");
                }
                let (wall, cpu) = (wall.elapsed(), cpu_time() - cpu);
                eprintln!(
                    "decode {} stream with {}: {:.2} ms/frame, cpu {:.2} s for {FRAMES} frames",
                    source,
                    decoder.name(),
                    wall.as_secs_f64() * 1000.0 / FRAMES as f64,
                    cpu.as_secs_f64()
                );
            }
        }
    }
}
