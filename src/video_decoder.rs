#![cfg(target_os = "macos")]

use std::ffi::c_void;
use std::fmt;
use std::ptr::{self, NonNull};
use std::sync::Arc;

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type CMFormatDescriptionRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type VTSessionRef = *mut c_void;

const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CV_PIXEL_FORMAT_420V: u32 = 0x3432_3076; // '420v' (NV12 video range)

type VTDecompressionOutputCallback = extern "C" fn(
    decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: CVPixelBufferRef,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: Option<VTDecompressionOutputCallback>,
    decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVPixelBufferMetalCompatibilityKey: CFStringRef;
    fn CVPixelBufferGetIOSurface(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const c_void,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTDecompressionPropertyKey_RealTime: CFStringRef;
    fn VTSessionSetProperty(
        session: VTSessionRef,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

pub struct DecodedVideoFrame {
    pixel_buffer: CVPixelBufferRef,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for DecodedVideoFrame {}
unsafe impl Sync for DecodedVideoFrame {}

impl fmt::Debug for DecodedVideoFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedVideoFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

impl DecodedVideoFrame {
    pub fn iosurface_ptr(&self) -> Option<NonNull<c_void>> {
        NonNull::new(unsafe { CVPixelBufferGetIOSurface(self.pixel_buffer) })
    }
}

impl Drop for DecodedVideoFrame {
    fn drop(&mut self) {
        if !self.pixel_buffer.is_null() {
            unsafe { CFRelease(self.pixel_buffer) };
        }
    }
}

extern "C" fn vt_output_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVPixelBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status == 0 && !image_buffer.is_null() && !source_frame_ref_con.is_null() {
        let slot = unsafe { &mut *(source_frame_ref_con as *mut CVPixelBufferRef) };
        unsafe { CFRetain(image_buffer) };
        *slot = image_buffer;
    }
}

pub struct VideoToolboxDecoder {
    session: VTDecompressionSessionRef,
    format_desc: CMFormatDescriptionRef,
    active_sps: Vec<u8>,
    active_pps: Vec<u8>,
    pending_sps: Vec<u8>,
    pending_pps: Vec<u8>,
    avcc_buf: Vec<u8>,
}

impl VideoToolboxDecoder {
    pub fn new() -> Self {
        Self {
            session: ptr::null_mut(),
            format_desc: ptr::null_mut(),
            active_sps: Vec::new(),
            active_pps: Vec::new(),
            pending_sps: Vec::new(),
            pending_pps: Vec::new(),
            avcc_buf: Vec::with_capacity(256 * 1024),
        }
    }

    pub fn decode(&mut self, annex_b: &[u8]) -> Option<Arc<DecodedVideoFrame>> {
        self.avcc_buf.clear();
        for nal in split_annex_b_nals(annex_b) {
            if nal.is_empty() {
                continue;
            }
            let nal_type = nal[0] & 0x1F;
            match nal_type {
                7 => {
                    self.pending_sps.clear();
                    self.pending_sps.extend_from_slice(nal);
                }
                8 => {
                    self.pending_pps.clear();
                    self.pending_pps.extend_from_slice(nal);
                }
                1..=5 => {
                    let len_be = (nal.len() as u32).to_be_bytes();
                    self.avcc_buf.extend_from_slice(&len_be);
                    self.avcc_buf.extend_from_slice(nal);
                }
                _ => {}
            }
        }

        if self.pending_sps.is_empty() || self.pending_pps.is_empty() {
            return None;
        }
        if self.session.is_null()
            || self.pending_sps != self.active_sps
            || self.pending_pps != self.active_pps
        {
            if !self.rebuild_session() {
                return None;
            }
            self.active_sps.clear();
            self.active_sps.extend_from_slice(&self.pending_sps);
            self.active_pps.clear();
            self.active_pps.extend_from_slice(&self.pending_pps);
        }

        if self.avcc_buf.is_empty() || self.session.is_null() || self.format_desc.is_null() {
            return None;
        }

        unsafe {
            let mut block_buf: CMBlockBufferRef = ptr::null_mut();
            let status = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                self.avcc_buf.as_mut_ptr() as *mut c_void,
                self.avcc_buf.len(),
                kCFAllocatorNull,
                ptr::null(),
                0,
                self.avcc_buf.len(),
                0,
                &mut block_buf,
            );
            if status != 0 || block_buf.is_null() {
                return None;
            }

            let sample_size = self.avcc_buf.len();
            let mut sample_buf: CMSampleBufferRef = ptr::null_mut();
            let status = CMSampleBufferCreateReady(
                kCFAllocatorDefault,
                block_buf,
                self.format_desc,
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                &mut sample_buf,
            );
            CFRelease(block_buf);
            if status != 0 || sample_buf.is_null() {
                return None;
            }

            let mut out_pixel_buffer: CVPixelBufferRef = ptr::null_mut();
            let mut info_flags = 0u32;
            let status = VTDecompressionSessionDecodeFrame(
                self.session,
                sample_buf,
                0, // synchronous decode
                &mut out_pixel_buffer as *mut CVPixelBufferRef as *mut c_void,
                &mut info_flags,
            );
            CFRelease(sample_buf);
            if status != 0 || out_pixel_buffer.is_null() {
                return None;
            }

            let width = CVPixelBufferGetWidth(out_pixel_buffer) as u32;
            let height = CVPixelBufferGetHeight(out_pixel_buffer) as u32;
            Some(Arc::new(DecodedVideoFrame {
                pixel_buffer: out_pixel_buffer,
                width,
                height,
            }))
        }
    }

    fn rebuild_session(&mut self) -> bool {
        self.teardown();
        unsafe {
            let ptrs = [self.pending_sps.as_ptr(), self.pending_pps.as_ptr()];
            let sizes = [self.pending_sps.len(), self.pending_pps.len()];
            let mut fmt_desc: CMFormatDescriptionRef = ptr::null_mut();
            let status = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                kCFAllocatorDefault,
                2,
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut fmt_desc,
            );
            if status != 0 || fmt_desc.is_null() {
                return false;
            }

            let pix_fmt = K_CV_PIXEL_FORMAT_420V as i32;
            let cf_pix_fmt = CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT32_TYPE,
                &pix_fmt as *const i32 as *const c_void,
            );
            let empty_dict = CFDictionaryCreate(
                kCFAllocatorDefault,
                ptr::null(),
                ptr::null(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let keys = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ];
            let values = [cf_pix_fmt, empty_dict, kCFBooleanTrue];
            let dst_attrs = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                values.as_ptr(),
                3,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            if !cf_pix_fmt.is_null() {
                CFRelease(cf_pix_fmt);
            }
            if !empty_dict.is_null() {
                CFRelease(empty_dict);
            }

            let cb = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(vt_output_callback),
                decompression_output_ref_con: ptr::null_mut(),
            };
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let status = VTDecompressionSessionCreate(
                kCFAllocatorDefault,
                fmt_desc,
                ptr::null(),
                dst_attrs,
                &cb,
                &mut session,
            );
            if !dst_attrs.is_null() {
                CFRelease(dst_attrs);
            }
            if status != 0 || session.is_null() {
                CFRelease(fmt_desc);
                return false;
            }

            let _ = VTSessionSetProperty(
                session,
                kVTDecompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            );

            self.format_desc = fmt_desc;
            self.session = session;
            true
        }
    }

    fn teardown(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
                self.session = ptr::null_mut();
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc);
                self.format_desc = ptr::null_mut();
            }
        }
    }
}

impl Drop for VideoToolboxDecoder {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;

    while i + 2 < data.len() {
        let sc_len = if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                Some(3)
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                Some(4)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(len) = sc_len {
            if let Some(start) = nal_start
                && i > start
            {
                nals.push(&data[start..i]);
            }
            i += len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start
        && start < data.len()
    {
        nals.push(&data[start..]);
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    type VTCompressionSessionRef = *mut c_void;
    type VTCompressionOutputCallback = extern "C" fn(
        output_callback_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        sample_buffer: CMSampleBufferRef,
    );

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferCreate(
            allocator: CFAllocatorRef,
            width: usize,
            height: usize,
            pixel_format_type: u32,
            pixel_buffer_attributes: CFDictionaryRef,
            pixel_buffer_out: *mut CVPixelBufferRef,
        ) -> OSStatus;
        fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
        fn CVPixelBufferUnlockBaseAddress(
            pixel_buffer: CVPixelBufferRef,
            unlock_flags: u64,
        ) -> OSStatus;
        fn CVPixelBufferGetBaseAddressOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> *mut u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(
            pixel_buffer: CVPixelBufferRef,
            plane_index: usize,
        ) -> usize;
    }

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
        fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
        fn CMBlockBufferGetDataPointer(
            the_buffer: CMBlockBufferRef,
            offset: usize,
            length_at_offset_out: *mut usize,
            total_length_out: *mut usize,
            data_pointer_out: *mut *mut u8,
        ) -> OSStatus;
        fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            video_desc: CMFormatDescriptionRef,
            parameter_set_index: usize,
            parameter_set_pointer_out: *mut *const u8,
            parameter_set_size_out: *mut usize,
            parameter_set_count_out: *mut usize,
            nal_unit_header_length_out: *mut i32,
        ) -> OSStatus;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        fn VTCompressionSessionCreate(
            allocator: CFAllocatorRef,
            width: i32,
            height: i32,
            codec_type: u32,
            encoder_specification: CFDictionaryRef,
            source_image_buffer_attributes: CFDictionaryRef,
            compressed_data_allocator: CFAllocatorRef,
            output_callback: Option<VTCompressionOutputCallback>,
            output_callback_ref_con: *mut c_void,
            compression_session_out: *mut VTCompressionSessionRef,
        ) -> OSStatus;
        fn VTCompressionSessionEncodeFrame(
            session: VTCompressionSessionRef,
            image_buffer: CVPixelBufferRef,
            pts: CMTime,
            duration: CMTime,
            frame_properties: CFDictionaryRef,
            source_frame_ref_con: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;
        fn VTCompressionSessionCompleteFrames(
            session: VTCompressionSessionRef,
            complete_until_pts: CMTime,
        ) -> OSStatus;
        fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
    }

    extern "C" fn test_enc_cb(
        ref_con: *mut c_void,
        _src_ref: *mut c_void,
        status: OSStatus,
        _flags: u32,
        sbuf: CMSampleBufferRef,
    ) {
        if status != 0 || sbuf.is_null() || ref_con.is_null() {
            return;
        }
        let out = unsafe { &mut *(ref_con as *mut Vec<u8>) };
        unsafe {
            let desc = CMSampleBufferGetFormatDescription(sbuf);
            if !desc.is_null() {
                let mut count = 0usize;
                let mut nal_len = 0i32;
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    desc,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut count,
                    &mut nal_len,
                ) == 0
                {
                    for idx in 0..count {
                        let mut p: *const u8 = ptr::null();
                        let mut sz = 0usize;
                        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                            desc,
                            idx,
                            &mut p,
                            &mut sz,
                            ptr::null_mut(),
                            ptr::null_mut(),
                        ) == 0
                            && !p.is_null()
                        {
                            out.extend_from_slice(&[0, 0, 0, 1]);
                            out.extend_from_slice(std::slice::from_raw_parts(p, sz));
                        }
                    }
                }
            }
            let bbuf = CMSampleBufferGetDataBuffer(sbuf);
            if !bbuf.is_null() {
                let mut total = 0usize;
                let mut data_ptr: *mut u8 = ptr::null_mut();
                if CMBlockBufferGetDataPointer(bbuf, 0, ptr::null_mut(), &mut total, &mut data_ptr)
                    == 0
                    && !data_ptr.is_null()
                {
                    let avcc = std::slice::from_raw_parts(data_ptr, total);
                    let mut pos = 0usize;
                    while pos + 4 <= avcc.len() {
                        let nlen = u32::from_be_bytes([
                            avcc[pos],
                            avcc[pos + 1],
                            avcc[pos + 2],
                            avcc[pos + 3],
                        ]) as usize;
                        pos += 4;
                        if pos + nlen <= avcc.len() {
                            out.extend_from_slice(&[0, 0, 0, 1]);
                            out.extend_from_slice(&avcc[pos..pos + nlen]);
                            pos += nlen;
                        } else {
                            break;
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn videotoolbox_h264_roundtrip_produces_iosurface() {
        let w = 640usize;
        let h = 360usize;
        let mut annex_b = Vec::new();

        unsafe {
            let mut enc: VTCompressionSessionRef = ptr::null_mut();
            let status = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                w as i32,
                h as i32,
                0x6176_6331, // 'avc1'
                ptr::null(),
                ptr::null(),
                kCFAllocatorDefault,
                Some(test_enc_cb),
                &mut annex_b as *mut Vec<u8> as *mut c_void,
                &mut enc,
            );
            assert_eq!(status, 0, "VTCompressionSessionCreate failed");

            let mut pb: CVPixelBufferRef = ptr::null_mut();
            assert_eq!(
                CVPixelBufferCreate(
                    kCFAllocatorDefault,
                    w,
                    h,
                    K_CV_PIXEL_FORMAT_420V,
                    ptr::null(),
                    &mut pb,
                ),
                0
            );
            CVPixelBufferLockBaseAddress(pb, 0);
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            let y_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            for row in 0..h {
                std::ptr::write_bytes(y_ptr.add(row * y_bpr), 180, w);
            }
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            let uv_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            for row in 0..(h / 2) {
                std::ptr::write_bytes(uv_ptr.add(row * uv_bpr), 128, w);
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);

            let pts = CMTime {
                value: 0,
                timescale: 60,
                flags: 1,
                epoch: 0,
            };
            let dur = CMTime {
                value: 1,
                timescale: 60,
                flags: 1,
                epoch: 0,
            };
            assert_eq!(
                VTCompressionSessionEncodeFrame(
                    enc,
                    pb,
                    pts,
                    dur,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                ),
                0
            );
            assert_eq!(VTCompressionSessionCompleteFrames(enc, pts), 0);
            CFRelease(pb);
            VTCompressionSessionInvalidate(enc);
            CFRelease(enc);
        }

        assert!(!annex_b.is_empty(), "expected Annex-B H.264 output");

        let mut decoder = VideoToolboxDecoder::new();
        let frame = decoder
            .decode(&annex_b)
            .expect("VideoToolboxDecoder should decode hardware H.264 Annex-B frame");
        assert_eq!(frame.width, w as u32);
        assert_eq!(frame.height, h as u32);
        assert!(
            frame.iosurface_ptr().is_some(),
            "decoded CVPixelBuffer must be IOSurface-backed for zero-copy Metal"
        );
    }
}
