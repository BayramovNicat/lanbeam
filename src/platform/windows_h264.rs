//! Windows Media Foundation H.264 hardware/software encoder for high-motion bursts.
//!
//! Prefers GPU hardware MFTs (NVENC, Intel QuickSync, AMD VCE/AMF) with zero-B-frame
//! low-latency CBR settings, and falls back to the built-in Windows Media Foundation
//! software H.264 MFT if no hardware MFT succeeds.

use std::ffi::c_void;
use std::io;
use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{E_FAIL, VARIANT_BOOL, VARIANT_TRUE};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMFActivate, IMFAttributes, IMFMediaBuffer,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput, METransformNeedInput,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::{HRESULT, Interface};

use super::{EncodedH264Frame, H264Encoder};

const TARGET_BITRATE_BPS: u32 = 16_000_000;
const TARGET_FPS: u32 = 60;
const GOP_FRAMES: u32 = 120;
const FRAME_DURATION_100NS: i64 = 10_000_000 / TARGET_FPS as i64;
const MF_E_NOTACCEPTING_HR: HRESULT = HRESULT(0xC00D36B5_u32 as i32);

enum PullOutput {
    Sample { clean_point: bool, len: usize },
    NeedMoreInput,
    StreamChange,
}

pub struct MfH264Encoder {
    width: u16,
    height: u16,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    provides_samples: bool,
    output_buf_size: u32,
    nv12_buf: Vec<u8>,
    encoded_buf: Vec<u8>,
    raw_sample_buf: Vec<u8>,
    sps_pps_cache: Vec<u8>,
    frame_index: u64,
    mf_started: bool,
}

unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    pub fn new(width: u16, height: u16) -> io::Result<Self> {
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("H.264 NV12 requires non-zero even dimensions, got {width}x{height}"),
            ));
        }

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(win_err)?;
        }

        let hw_flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let sw_flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );

        let mut last_err = io::Error::other("no Media Foundation H.264 encoder available");
        for (label, flags) in [("hardware", hw_flags), ("software", sw_flags)] {
            match Self::try_init_with_flags(width, height, flags) {
                Ok(enc) => {
                    eprintln!(
                        "[lanbeam-host] initialized {label} MF H.264 encoder ({width}x{height})"
                    );
                    return Ok(enc);
                }
                Err(err) => {
                    last_err = err;
                }
            }
        }

        unsafe {
            let _ = MFShutdown();
        }
        Err(last_err)
    }

    fn try_init_with_flags(
        width: u16,
        height: u16,
        flags: MFT_ENUM_FLAG,
    ) -> io::Result<Self> {
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                None,
                Some(&out_info),
                &mut activates_ptr,
                &mut count,
            )
            .map_err(win_err)?;
        }

        let mut candidates = Vec::new();
        if !activates_ptr.is_null() {
            unsafe {
                let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
                for slot in slice.iter_mut() {
                    if let Some(act) = slot.take() {
                        candidates.push(act);
                    }
                }
                CoTaskMemFree(Some(activates_ptr as *const c_void));
            }
        }

        let mut last_err = io::Error::other("no matching MF H.264 MFT candidates");
        for activate in candidates {
            match Self::activate_and_configure(activate, width, height) {
                Ok(enc) => return Ok(enc),
                Err(err) => last_err = err,
            }
        }
        Err(last_err)
    }

    fn activate_and_configure(
        activate: IMFActivate,
        width: u16,
        height: u16,
    ) -> io::Result<Self> {
        let transform: IMFTransform = unsafe { activate.ActivateObject().map_err(win_err)? };
        let res = Self::configure_transform(transform.clone(), width, height);
        if res.is_err() {
            unsafe {
                if let Ok(shutdown) = transform.cast::<IMFShutdown>() {
                    let _ = shutdown.Shutdown();
                }
                let _ = activate.ShutdownObject();
            }
        }
        res
    }

    fn configure_transform(
        transform: IMFTransform,
        width: u16,
        height: u16,
    ) -> io::Result<Self> {
        let event_gen = unsafe {
            let is_async = transform
                .GetAttributes()
                .ok()
                .and_then(|attrs| attrs.GetUINT32(&MF_TRANSFORM_ASYNC).ok())
                .unwrap_or(0)
                != 0;
            if is_async {
                let attrs: IMFAttributes = transform.GetAttributes().map_err(win_err)?;
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(win_err)?;
                Some(transform.cast::<IMFMediaEventGenerator>().map_err(win_err)?)
            } else {
                None
            }
        };

        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        if let Some(api) = &codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncCommonLowLatency, &variant_bool(true));
                let _ = api.SetValue(
                    &CODECAPI_AVEncCommonRateControlMode,
                    &variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32),
                );
                let _ = api.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &variant_u32(TARGET_BITRATE_BPS),
                );
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &variant_u32(GOP_FRAMES));
                let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &variant_bool(true));
            }
        }

        let out_mt = unsafe { create_h264_output_type(width, height)? };
        unsafe {
            transform.SetOutputType(0, &out_mt, 0).map_err(win_err)?;
        }

        let in_mt = unsafe { create_nv12_input_type(width, height)? };
        unsafe {
            transform.SetInputType(0, &in_mt, 0).map_err(win_err)?;
        }

        if let Some(api) = &codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
            }
        }

        let stream_info = unsafe { transform.GetOutputStreamInfo(0).map_err(win_err)? };
        let provides_samples = (stream_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let min_buf = (width as u32) * (height as u32);
        let output_buf_size = stream_info.cbSize.max(min_buf);

        let mut sps_pps_cache = Vec::new();
        if let Ok(curr_out) = unsafe { transform.GetOutputCurrentType(0) } {
            extract_sequence_header(&curr_out, &mut sps_pps_cache);
        }

        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(win_err)?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(win_err)?;
        }

        Ok(Self {
            width,
            height,
            transform,
            event_gen,
            codec_api,
            provides_samples,
            output_buf_size,
            nv12_buf: Vec::with_capacity((width as usize) * (height as usize) * 3 / 2),
            encoded_buf: Vec::with_capacity(256 * 1024),
            raw_sample_buf: Vec::with_capacity(256 * 1024),
            sps_pps_cache,
            frame_index: 0,
            mf_started: true,
        })
    }

    fn create_input_sample(&mut self) -> io::Result<IMFSample> {
        unsafe {
            let sample = MFCreateSample().map_err(win_err)?;
            let buf = MFCreateMemoryBuffer(self.nv12_buf.len() as u32).map_err(win_err)?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(win_err)?;
            std::ptr::copy_nonoverlapping(self.nv12_buf.as_ptr(), ptr, self.nv12_buf.len());
            buf.Unlock().map_err(win_err)?;
            buf.SetCurrentLength(self.nv12_buf.len() as u32)
                .map_err(win_err)?;
            sample.AddBuffer(&buf).map_err(win_err)?;
            let pts = (self.frame_index as i64) * FRAME_DURATION_100NS;
            sample.SetSampleTime(pts).map_err(win_err)?;
            sample
                .SetSampleDuration(FRAME_DURATION_100NS)
                .map_err(win_err)?;
            Ok(sample)
        }
    }

    fn pull_output_once(&mut self) -> io::Result<PullOutput> {
        let mut status: u32 = 0;
        let sample_opt: Option<IMFSample> = if self.provides_samples {
            None
        } else {
            unsafe {
                let s = MFCreateSample().map_err(win_err)?;
                let b: IMFMediaBuffer =
                    MFCreateMemoryBuffer(self.output_buf_size).map_err(win_err)?;
                s.AddBuffer(&b).map_err(win_err)?;
                Some(s)
            }
        };

        let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(sample_opt),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];

        let res = unsafe { self.transform.ProcessOutput(0, &mut out_bufs, &mut status) };

        let [out_buf] = out_bufs;
        let returned_sample = ManuallyDrop::into_inner(out_buf.pSample);
        let _returned_events = ManuallyDrop::into_inner(out_buf.pEvents);

        match res {
            Ok(()) => {
                let Some(sample) = returned_sample else {
                    return Ok(PullOutput::NeedMoreInput);
                };
                unsafe {
                    let clean_point = sample
                        .GetUINT32(&MFSampleExtension_CleanPoint)
                        .unwrap_or(0)
                        != 0;
                    let buf = sample.ConvertToContiguousBuffer().map_err(win_err)?;
                    let mut ptr: *mut u8 = std::ptr::null_mut();
                    let mut cur_len: u32 = 0;
                    buf.Lock(&mut ptr, None, Some(&mut cur_len))
                        .map_err(win_err)?;
                    let len = cur_len as usize;
                    self.raw_sample_buf.clear();
                    if len > 0 && !ptr.is_null() {
                        self.raw_sample_buf
                            .extend_from_slice(std::slice::from_raw_parts(ptr, len));
                    }
                    buf.Unlock().map_err(win_err)?;
                    Ok(PullOutput::Sample { clean_point, len })
                }
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                Ok(PullOutput::NeedMoreInput)
            }
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    if let Ok(new_type) = self.transform.GetOutputAvailableType(0, 0) {
                        let _ = self.transform.SetOutputType(0, &new_type, 0);
                        extract_sequence_header(&new_type, &mut self.sps_pps_cache);
                    }
                }
                Ok(PullOutput::StreamChange)
            }
            Err(err) => Err(win_err(err)),
        }
    }

    fn drain_sync_outputs(&mut self, clean_point: &mut bool) -> io::Result<()> {
        let mut stream_changes = 0u32;
        loop {
            match self.pull_output_once()? {
                PullOutput::Sample {
                    clean_point: cp,
                    len,
                } => {
                    if len > 0 {
                        *clean_point |= cp;
                        self.encoded_buf.extend_from_slice(&self.raw_sample_buf);
                    }
                }
                PullOutput::StreamChange => {
                    stream_changes += 1;
                    if stream_changes >= 4 {
                        break;
                    }
                }
                PullOutput::NeedMoreInput => break,
            }
        }
        Ok(())
    }

    fn process_sync(&mut self, sample: &IMFSample) -> io::Result<bool> {
        let mut clean_point = false;
        self.encoded_buf.clear();

        // Drain any stale pending output first if ProcessInput reports MF_E_NOTACCEPTING.
        let feed_res = unsafe { self.transform.ProcessInput(0, sample, 0) };
        if let Err(err) = feed_res {
            if err.code() == MF_E_NOTACCEPTING_HR {
                self.drain_sync_outputs(&mut clean_point)?;
                unsafe { self.transform.ProcessInput(0, sample, 0).map_err(win_err)? };
            } else {
                return Err(win_err(err));
            }
        }

        self.drain_sync_outputs(&mut clean_point)?;
        Ok(clean_point)
    }

    fn process_async(&mut self, sample: &IMFSample) -> io::Result<bool> {
        let Some(event_gen) = self.event_gen.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "async MFT missing event generator",
            ));
        };

        let mut fed_input = false;
        let mut clean_point = false;
        self.encoded_buf.clear();

        // Cap event iterations per frame so a misbehaving MFT cannot spin indefinitely.
        for _ in 0..32 {
            let ev = unsafe {
                event_gen
                    .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                    .map_err(win_err)?
            };
            let ev_type = unsafe { ev.GetType().map_err(win_err)? };
            if ev_type == METransformNeedInput.0 as u32 {
                if !fed_input {
                    unsafe {
                        self.transform.ProcessInput(0, sample, 0).map_err(win_err)?;
                    }
                    fed_input = true;
                } else {
                    // Encoder wants another input frame before emitting output.
                    break;
                }
            } else if ev_type == METransformHaveOutput.0 as u32 {
                let mut got_sample = false;
                for _ in 0..2 {
                    match self.pull_output_once()? {
                        PullOutput::Sample {
                            clean_point: cp,
                            len,
                        } => {
                            if len > 0 {
                                clean_point |= cp;
                                self.encoded_buf.extend_from_slice(&self.raw_sample_buf);
                                got_sample = true;
                            }
                            break;
                        }
                        PullOutput::StreamChange => continue,
                        PullOutput::NeedMoreInput => break,
                    }
                }
                if got_sample && fed_input {
                    break;
                }
            }
        }

        Ok(clean_point)
    }

    fn finalize_annex_b(&mut self, mut clean_point: bool) -> bool {
        if self.encoded_buf.is_empty() {
            return false;
        }

        let (has_sps, has_idr, extracted_sps_pps) = scan_annex_b(&self.encoded_buf);
        if !extracted_sps_pps.is_empty() {
            self.sps_pps_cache.clear();
            self.sps_pps_cache.extend_from_slice(&extracted_sps_pps);
        }
        if has_idr {
            clean_point = true;
        }

        // Hardware encoders sometimes omit SPS/PPS on subsequent IDRs; prepend cached
        // SPS/PPS so VideoToolbox never rejects an IDR during mode transitions.
        if clean_point && !has_sps && !self.sps_pps_cache.is_empty() {
            let mut combined = Vec::with_capacity(self.sps_pps_cache.len() + self.encoded_buf.len());
            combined.extend_from_slice(&self.sps_pps_cache);
            combined.extend_from_slice(&self.encoded_buf);
            self.encoded_buf = combined;
        }

        clean_point
    }
}

impl H264Encoder for MfH264Encoder {
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride_bytes: usize,
        force_keyframe: bool,
    ) -> io::Result<Option<EncodedH264Frame<'_>>> {
        crate::codec::bgra_to_nv12(
            bgra,
            stride_bytes,
            self.width as usize,
            self.height as usize,
            &mut self.nv12_buf,
        );

        if force_keyframe && let Some(api) = &self.codec_api {
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
            }
        }

        let sample = self.create_input_sample()?;
        self.frame_index = self.frame_index.wrapping_add(1);

        let clean_point = if self.event_gen.is_some() {
            self.process_async(&sample)?
        } else {
            self.process_sync(&sample)?
        };

        if self.encoded_buf.is_empty() {
            return Ok(None);
        }

        let is_keyframe = self.finalize_annex_b(clean_point);
        Ok(Some(EncodedH264Frame {
            data: &self.encoded_buf,
            is_keyframe,
        }))
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        if self.mf_started {
            unsafe {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                    let _ = shutdown.Shutdown();
                }
                let _ = MFShutdown();
            }
            self.mf_started = false;
        }
    }
}

unsafe fn create_h264_output_type(width: u16, height: u16) -> io::Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType().map_err(win_err)?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(win_err)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(win_err)?;
        mt.SetUINT32(&MF_MT_AVG_BITRATE, TARGET_BITRATE_BPS)
            .map_err(win_err)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(win_err)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width as u32, height as u32))
            .map_err(win_err)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(TARGET_FPS, 1))
            .map_err(win_err)?;
        mt.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)
            .map_err(win_err)?;
        Ok(mt)
    }
}

unsafe fn create_nv12_input_type(width: u16, height: u16) -> io::Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType().map_err(win_err)?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(win_err)?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
            .map_err(win_err)?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(win_err)?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width as u32, height as u32))
            .map_err(win_err)?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(TARGET_FPS, 1))
            .map_err(win_err)?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))
            .map_err(win_err)?;
        Ok(mt)
    }
}

fn extract_sequence_header(mt: &IMFMediaType, out: &mut Vec<u8>) {
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut size: u32 = 0;
    unsafe {
        if mt
            .GetAllocatedBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut ptr, &mut size)
            .is_ok()
            && !ptr.is_null()
            && size > 0
        {
            let slice = std::slice::from_raw_parts(ptr, size as usize);
            if slice.starts_with(&[0, 0, 0, 1]) || slice.starts_with(&[0, 0, 1]) {
                out.clear();
                out.extend_from_slice(slice);
            }
            CoTaskMemFree(Some(ptr as *const c_void));
        }
    }
}

/// Scans an Annex-B byte stream for SPS (type 7), PPS (type 8), and IDR (type 5).
/// Returns `(has_sps, has_idr, collected_sps_pps_annex_b)`.
fn scan_annex_b(data: &[u8]) -> (bool, bool, Vec<u8>) {
    let mut has_sps = false;
    let mut has_idr = false;
    let mut param_sets = Vec::new();

    let mut i = 0;
    let len = data.len();
    let mut current_start: Option<usize> = None;

    while i < len {
        let sc_len = if i + 3 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            4
        } else if i + 2 < len && data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(prev) = current_start {
                record_nal(&data[prev..i], &mut has_sps, &mut has_idr, &mut param_sets);
            }
            current_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }

    if let Some(prev) = current_start {
        record_nal(&data[prev..], &mut has_sps, &mut has_idr, &mut param_sets);
    }

    (has_sps, has_idr, param_sets)
}

fn record_nal(
    nal: &[u8],
    has_sps: &mut bool,
    has_idr: &mut bool,
    param_sets: &mut Vec<u8>,
) {
    if nal.is_empty() {
        return;
    }
    match nal[0] & 0x1F {
        7 => {
            *has_sps = true;
            param_sets.extend_from_slice(&[0, 0, 0, 1]);
            param_sets.extend_from_slice(nal);
        }
        8 => {
            param_sets.extend_from_slice(&[0, 0, 0, 1]);
            param_sets.extend_from_slice(nal);
        }
        5 => {
            *has_idr = true;
        }
        _ => {}
    }
}

#[inline]
const fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn variant_bool(val: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: if val { VARIANT_TRUE } else { VARIANT_BOOL(0) },
                },
            }),
        },
    }
}

fn variant_u32(val: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: val },
            }),
        },
    }
}

fn win_err(err: windows::core::Error) -> io::Error {
    if err.code() == E_FAIL {
        io::Error::other(format!("Media Foundation E_FAIL: {err}"))
    } else {
        io::Error::other(err.to_string())
    }
}
