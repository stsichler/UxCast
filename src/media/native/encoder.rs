//! H.264/H.265 encoders of Media Foundation: those of the graphics drivers,
//! and the software encoder of Windows.

use std::mem::ManuallyDrop;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};
use windows_sys::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
    ProcessPowerThrottling, SetProcessInformation,
};

use super::screen::adapters;
use crate::media::bitstream::Codec;
use crate::media::video::VideoConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Encoder {
    /// First one that works: nvenc, qsv, amf, software
    Auto,
    /// NVIDIA NVENC
    Nvenc,
    /// Intel Quick Sync Video
    Qsv,
    /// AMD graphics
    Amf,
    /// The software encoder of Windows (H.264 only)
    Software,
}

impl Encoder {
    pub const CANDIDATES: &[Encoder] = &[
        Encoder::Nvenc,
        Encoder::Qsv,
        Encoder::Amf,
        Encoder::Software,
    ];

    pub fn is_hardware(self) -> bool {
        !matches!(self, Encoder::Auto | Encoder::Software)
    }

    /// H.265 is too slow in software (18.5 frames/s for 1080p).
    pub fn supports(self, codec: Codec) -> bool {
        self != Encoder::Auto && (self.is_hardware() || codec == Codec::H264)
    }

    /// Name for a supported codec.
    pub fn name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (Encoder::Nvenc, Codec::H264) => "NVIDIA H.264 Encoder MFT",
            (Encoder::Nvenc, Codec::H265) => "NVIDIA HEVC Encoder MFT",
            (Encoder::Qsv, Codec::H264) => "Intel Quick Sync H.264 Encoder MFT",
            (Encoder::Qsv, Codec::H265) => "Intel Quick Sync HEVC Encoder MFT",
            (Encoder::Amf, Codec::H264) => "AMD H.264 Encoder MFT",
            (Encoder::Amf, Codec::H265) => "AMD HEVC Encoder MFT",
            (Encoder::Software, Codec::H264) => "Windows H.264 Encoder MFT",
            _ => panic!("unsupported codec"),
        }
    }

    /// PCI vendor as Media Foundation names it.
    fn vendors(self) -> &'static [&'static str] {
        match self {
            Encoder::Nvenc => &["VEN_10DE"],
            Encoder::Qsv => &["VEN_8086"],
            Encoder::Amf => &["VEN_1002", "VEN_1022"],
            Encoder::Auto | Encoder::Software => &[],
        }
    }
}

fn subtype(codec: Codec) -> GUID {
    match codec {
        Codec::H264 => MFVideoFormat_H264,
        Codec::H265 => MFVideoFormat_HEVC,
    }
}

/// Fine ticks of the Windows timer, for Intel's encoder only: inside, it waits
/// for the graphics card in ticks, by default of 15.6 ms. That is too slow for
/// 60 frames per second. Our own code waits for events instead.
pub struct FineTicks(());

impl FineTicks {
    pub fn needed_by(encoder: Encoder) -> Option<Self> {
        if encoder != Encoder::Qsv {
            return None;
        }
        Self::keep_without_window(PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION);
        // SAFETY: plain value; undone on drop
        (unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR).then_some(Self(()))
    }

    /// Windows 11 ignores the fine ticks for programs without a visible
    /// window, unless told otherwise. `control`: that flag, or 0 to leave it
    /// to Windows again.
    fn keep_without_window(control: u32) {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: control,
            StateMask: 0,
        };
        // Fails on Windows 10, which does not ignore them
        // SAFETY: valid pointer and size
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of_val(&state) as u32,
            )
        };
    }
}

impl Drop for FineTicks {
    fn drop(&mut self) {
        // SAFETY: as often as timeBeginPeriod succeeded
        unsafe { timeEndPeriod(1) };
        Self::keep_without_window(0);
    }
}

/// An encoder that Windows offers.
pub struct Found {
    activate: IMFActivate,
    /// Graphics adapter of a hardware encoder.
    pub adapter: Option<u64>,
}

/// The encoder of this kind for `codec`, if Windows has one.
pub fn find(encoder: Encoder, codec: Codec) -> Result<Option<Found>> {
    if !encoder.supports(codec) {
        return Ok(None);
    }
    if !encoder.is_hardware() {
        let found = list(codec, MFT_ENUM_FLAG_SYNCMFT, None)?;
        let found = found.into_iter().next();
        return Ok(found.map(|activate| Found {
            activate,
            adapter: None,
        }));
    }
    for (_, adapter) in adapters()? {
        for activate in list(codec, MFT_ENUM_FLAG_HARDWARE, Some(adapter))? {
            let vendor = string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
            if vendor.is_some_and(|v| encoder.vendors().iter().any(|e| v.contains(e))) {
                return Ok(Some(Found {
                    activate,
                    adapter: Some(adapter),
                }));
            }
        }
    }
    Ok(None)
}

/// Encoders for `codec`, only those of `adapter` if given (hardware).
fn list(codec: Codec, flags: MFT_ENUM_FLAG, adapter: Option<u64>) -> Result<Vec<IMFActivate>> {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype(codec),
    };
    let (mut list, mut count) = (std::ptr::null_mut(), 0);
    // SAFETY: valid pointers; the list and its entries are ours afterwards
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.context("no attributes")?;
        if let Some(luid) = adapter {
            attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &luid.to_ne_bytes())?;
        }
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&output),
            &attributes,
            &mut list,
            &mut count,
        )
        .context("cannot list encoders")?;
        let all = (0..count as usize)
            .filter_map(|i| std::ptr::read(list.add(i)))
            .collect();
        CoTaskMemFree(Some(list as _));
        Ok(all)
    }
}

/// A string attribute.
fn string(attributes: &IMFActivate, key: &GUID) -> Option<String> {
    let (mut s, mut len) = (PWSTR::null(), 0);
    // SAFETY: the string is ours afterwards
    unsafe {
        attributes.GetAllocatedString(key, &mut s, &mut len).ok()?;
        let text = s.to_string().ok();
        CoTaskMemFree(Some(s.0 as _));
        text
    }
}

/// Frame format with size, rate and colours: BT.709, 16-235.
pub fn video_type(subtype: &GUID, cfg: &VideoConfig) -> Result<IMFMediaType> {
    // SAFETY: plain values
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(
            &MF_MT_FRAME_SIZE,
            u64::from(cfg.width) << 32 | u64::from(cfg.height),
        )?;
        t.SetUINT64(&MF_MT_FRAME_RATE, u64::from(cfg.fps) << 32 | 1)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        Ok(t)
    }
}

/// Takes the encoded frames out of an encoder; for one thread.
pub struct Outlet {
    transform: IMFTransform,
    /// Where the encoder puts its frames, unless it brings its own samples.
    sample: Option<IMFSample>,
    asynchronous: bool,
}

impl Outlet {
    /// The next encoded frame, if there is one. `f` gets the access unit
    /// (Annex B), its capture time (Media Foundation time) and whether it is
    /// a keyframe, while the data is locked.
    pub fn next<T>(&self, f: impl FnOnce(&[u8], i64, bool) -> T) -> Result<Option<T>> {
        loop {
            let mut buffer = MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(self.sample.clone()),
                ..Default::default()
            };
            let mut status = 0;
            // SAFETY: the sample and events in `buffer` are released here
            let (result, sample) = unsafe {
                let buffers = std::slice::from_mut(&mut buffer);
                let result = self.transform.ProcessOutput(0, buffers, &mut status);
                ManuallyDrop::drop(&mut buffer.pEvents);
                (result, ManuallyDrop::take(&mut buffer.pSample))
            };
            match result {
                Ok(()) => {
                    let sample = sample.context("encoder gave no frame")?;
                    return Self::read(&sample, f).map(Some);
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: plain values
                    unsafe {
                        let t = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &t, 0)?;
                    }
                    // An asynchronous encoder announces the frame again
                    if self.asynchronous {
                        return Ok(None);
                    }
                }
                Err(e) => bail!("encoder gives no frame: {e}"),
            }
        }
    }

    fn read<T>(sample: &IMFSample, f: impl FnOnce(&[u8], i64, bool) -> T) -> Result<T> {
        // SAFETY: the data stays locked while it is read
        unsafe {
            let time = sample.GetSampleTime()?;
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint);
            let keyframe = keyframe.unwrap_or(0) != 0;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut p, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(p, len as usize);
            let result = f(data, time, keyframe);
            buffer.Unlock()?;
            Ok(result)
        }
    }
}

/// A running encoder.
pub struct Mft {
    activate: IMFActivate,
    transform: IMFTransform,
    codec_api: ICodecAPI,
    /// Events of an asynchronous encoder: it asks for input and announces output.
    pub events: Option<IMFMediaEventGenerator>,
    /// The way out for encoded frames, until somebody takes it.
    pub outlet: Option<Outlet>,
    pub input_type: IMFMediaType,
}

impl Mft {
    /// `manager`: frames come in graphics memory of that device.
    pub fn start(
        found: &Found,
        codec: Codec,
        cfg: &VideoConfig,
        manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Self> {
        // SAFETY: plain values; the encoder is shut down on drop
        unsafe {
            let transform: IMFTransform = found
                .activate
                .ActivateObject()
                .context("cannot create encoder")?;
            let attributes = transform.GetAttributes()?;
            let mut events = None;
            if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                events = Some(transform.cast()?);
            }
            let mut mft = Self {
                activate: found.activate.clone(),
                codec_api: transform.cast().context("encoder without settings")?,
                transform,
                events,
                outlet: None,
                input_type: video_type(&MFVideoFormat_NV12, cfg)?,
            };
            if let Some(m) = manager {
                mft.transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, m.as_raw() as usize)
                    .context("encoder does not take frames in graphics memory")?;
            }
            let bits = cfg.bitrate_kbps * 1000;
            let gop = cfg.keyframe_interval.max(1);
            mft.set(
                &CODECAPI_AVEncCommonRateControlMode,
                (eAVEncCommonRateControlMode_CBR.0 as u32).into(),
            )?;
            mft.set(&CODECAPI_AVEncCommonMeanBitRate, bits.into())?;
            mft.set(&CODECAPI_AVLowLatencyMode, true.into())?;
            mft.set(&CODECAPI_AVEncMPVGOPSize, gop.into())?;
            // NVIDIA does not take it, and makes no B-frames anyway
            let _ = mft.set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            let output = video_type(&subtype(codec), cfg)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bits)?;
            let profile = match codec {
                Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                Codec::H265 => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
            mft.transform
                .SetOutputType(0, &output, 0)
                .context("encoder does not take the output format")?;
            mft.transform
                .SetInputType(0, &mft.input_type, 0)
                .context("encoder does not take NV12")?;
            let info = mft.transform.GetOutputStreamInfo(0)?;
            let provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            let mut sample = None;
            if !provides {
                let size = info.cbSize.max(crate::media::FRAME_BUFFER as u32);
                let own = MFCreateSample()?;
                own.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                sample = Some(own);
            }
            mft.outlet = Some(Outlet {
                transform: mft.transform.clone(),
                sample,
                asynchronous: mft.events.is_some(),
            });
            mft.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(mft)
        }
    }

    fn set(&self, key: &GUID, value: VARIANT) -> Result<()> {
        // SAFETY: plain values
        unsafe { self.codec_api.SetValue(key, &value) }.context("encoder setting not taken")
    }

    /// The next frame is to be a keyframe.
    pub fn force_keyframe(&self) -> Result<()> {
        self.set(&CODECAPI_AVEncVideoForceKeyFrame, 1u32.into())
    }

    pub fn input(&self, sample: &IMFSample) -> Result<()> {
        // SAFETY: plain values
        unsafe { self.transform.ProcessInput(0, sample, 0) }
            .context("encoder does not take the frame")
    }

    /// No more input: an asynchronous encoder finishes what it has and then
    /// sends `METransformDrainComplete`.
    pub fn drain(&self) -> Result<()> {
        // SAFETY: plain values
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)?;
        }
        Ok(())
    }

    pub fn transform(&self) -> IMFTransform {
        self.transform.clone()
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        // SAFETY: plain values. Shutting down ends the event queue, too.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.transform.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}
