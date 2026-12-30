//! Video by Windows' own encoders (Media Foundation): the graphics card's where there is one, else Microsoft's. One
//! picture in, the same picture out: no picture refers to a later one and nothing waits for the next.

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, Result};

use crate::wire::Encoding;

/// A codec, by the name viewers ask for it and its number in a picture's header.
#[derive(Clone, Copy, PartialEq)]
pub enum Codec {
	H264 = 1,
	Hevc = 2,
}

impl Codec {
	pub fn named(name: &str) -> Option<Self> {
		match name {
			"h264" => Some(Codec::H264),
			"hevc" => Some(Codec::Hevc),
			_ => None,
		}
	}

	pub fn name(self) -> &'static str {
		match self {
			Codec::H264 => "h264",
			Codec::Hevc => "hevc",
		}
	}

	fn subtype(self) -> GUID {
		match self {
			Codec::H264 => MFVideoFormat_H264,
			Codec::Hevc => MFVideoFormat_HEVC,
		}
	}

	/// High, and Main.
	fn profile(self) -> u32 {
		match self {
			Codec::H264 => eAVEncH264VProfile_High.0 as u32,
			Codec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
		}
	}
}

/// Media Foundation, started while this lives.
pub struct Media;

impl Media {
	pub fn start() -> Result<Self> {
		unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map(|()| Media)
	}
}

impl Drop for Media {
	fn drop(&mut self) {
		let _ = unsafe { MFShutdown() };
	}
}

/// How long an encoder may take for one picture before it counts as stuck.
const PATIENCE: Duration = Duration::from_secs(2);

/// The pictures per second an encoder is told to expect.
const PICTURES: u64 = 60;

/// Why no encoder could start, with every attempt that failed.
#[derive(Debug)]
pub struct StartError {
	/// The whole reason, for a person or an agent.
	pub message: String,
	/// Each enumeration or encoder failure, with its Windows error.
	pub attempts: Vec<String>,
}

/// An encoder at work.
pub struct Encoder {
	transform: IMFTransform,
	settings: ICodecAPI,
	/// Graphics cards' encoders say by events when they take and give a picture.
	events: Option<IMFMediaEventGenerator>,
	said: Said,
	/// Whether the encoder brings the memory of what it gives.
	brings: bool,
	/// The most one picture takes, encoded.
	most: u32,
	/// What a decoder needs before a key frame.
	parameters: Vec<u8>,
	/// Whether the graphics card encodes.
	pub hardware: bool,
}

impl Encoder {
	/// Starts the best encoder for `codec` at `width` by `height` pixels and `rate` bits per second, in `encoding`'s order.
	/// Every failed attempt is kept: a hardware failure must not hide a useful software failure, or prevent the fallback.
	pub fn start(
		codec: Codec,
		(width, height): (u32, u32),
		rate: u32,
		encoding: Encoding,
	) -> std::result::Result<Self, StartError> {
		let modes: &[bool] = match encoding {
			Encoding::Auto => &[true, false],
			Encoding::Hardware => &[true],
			Encoding::Software => &[false],
		};
		let mut attempts = Vec::new();
		for &hardware in modes {
			let kind = if hardware { "hardware" } else { "software" };
			match candidates(codec, hardware) {
				Ok(found) => {
					if found.is_empty() {
						attempts.push(format!("{kind}: no {} encoder found", codec.name()));
					}
					for (at, candidate) in found.iter().enumerate() {
						match Self::with(candidate, codec, (width, height), rate, hardware) {
							Ok(encoder) => return Ok(encoder),
							Err(error) => {
								let label = candidate_name(candidate)
									.map_or_else(|| format!("#{}", at + 1), |name| format!("'{name}'"));
								attempts.push(format!("{kind} encoder {label}: {}", windows_error(&error)));
							}
						}
					}
				}
				Err(error) => attempts.push(format!("{kind} enumeration: {}", windows_error(&error))),
			}
		}
		let mode = match encoding {
			Encoding::Auto => "auto (hardware, then software)",
			Encoding::Hardware => "hardware only",
			Encoding::Software => "software only",
		};
		Err(StartError {
			message: format!(
				"no {} video encoder at {width} by {height} pixels with {mode} encoding: {}",
				codec.name(),
				attempts.join("; ")
			),
			attempts,
		})
	}

	fn with(candidate: &IMFActivate, codec: Codec, size: (u32, u32), rate: u32, hardware: bool) -> Result<Self> {
		unsafe {
			let transform: IMFTransform = candidate.ActivateObject()?;
			let mut events = None;
			if let Ok(about) = transform.GetAttributes()
				&& about.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0
			{
				about.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
				events = Some(transform.cast()?);
			}
			let settings: ICodecAPI = transform.cast()?;
			let set = |setting: GUID, value: VARIANT| settings.SetValue(&setting, &value);
			// Not every encoder knows each of these.
			let _ = set(CODECAPI_AVLowLatencyMode, true.into());
			let modes = [eAVEncCommonRateControlMode_LowDelayVBR, eAVEncCommonRateControlMode_CBR];
			let _ = modes
				.into_iter()
				.find(|mode| set(CODECAPI_AVEncCommonRateControlMode, (mode.0 as u32).into()).is_ok());
			let _ = set(CODECAPI_AVEncCommonMeanBitRate, rate.into());
			let _ = set(CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
			// Fast over small: a picture late is worse than one with a few more bits.
			let _ = set(CODECAPI_AVEncCommonQualityVsSpeed, 0u32.into());
			// Key frames come when they are asked for.
			let _ = set(CODECAPI_AVEncMPVGOPSize, 1_000_000u32.into());
			let coded = described(codec.subtype(), size)?;
			coded.SetUINT32(&MF_MT_AVG_BITRATE, rate)?;
			coded.SetUINT32(&MF_MT_MPEG2_PROFILE, codec.profile())?;
			transform.SetOutputType(0, &coded, 0)?;
			transform.SetInputType(0, &described(MFVideoFormat_NV12, size)?, 0)?;
			let about = transform.GetOutputStreamInfo(0)?;
			let brings = MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;
			transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
			transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
			Ok(Encoder {
				settings,
				events,
				said: Said::default(),
				brings: about.dwFlags & brings as u32 != 0,
				most: about.cbSize.max(size.0 * size.1 * 3 / 2 + 4096),
				parameters: Vec::new(),
				transform,
				hardware,
			})
		}
	}

	/// Changes the bits per second it aims for.
	pub fn set_rate(&self, rate: u32) {
		let _ = unsafe { self.settings.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &rate.into()) };
	}

	/// Encodes `frame`, a picture in NV12 taken at `time` microseconds, as a key frame with `key`: its Annex B bytes, or
	/// nothing when the encoder left it out to keep its rate.
	pub fn encode(&mut self, frame: &[u8], time: u64, key: bool) -> Result<Option<Vec<u8>>> {
		unsafe {
			if key {
				self.settings
					.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &1u32.into())?;
			}
			let sample = sample(frame.len() as u32)?;
			let memory = sample.GetBufferByIndex(0)?;
			let mut bytes = std::ptr::null_mut();
			memory.Lock(&mut bytes, None, None)?;
			std::slice::from_raw_parts_mut(bytes, frame.len()).copy_from_slice(frame);
			memory.Unlock()?;
			memory.SetCurrentLength(frame.len() as u32)?;
			sample.SetSampleTime(time as i64 * 10)?;
			sample.SetSampleDuration(10_000_000 / PICTURES as i64)?;
			self.wait(METransformNeedInput)?;
			self.transform.ProcessInput(0, &sample, 0)?;
			if self.events.is_some() && !self.wait(METransformHaveOutput)? {
				return Ok(None);
			}
			self.take()
		}
	}

	/// Waits until an encoder that works by events has said `what`; answers whether it did. Others are always ready.
	unsafe fn wait(&mut self, what: MF_EVENT_TYPE) -> Result<bool> {
		let Some(events) = &self.events else { return Ok(true) };
		let deadline = Instant::now() + PATIENCE;
		while !self.said.take(what) {
			match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
				Ok(event) => self.said.note(unsafe { event.GetType()? }),
				Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
					if Instant::now() > deadline {
						return if what == METransformNeedInput {
							Err(error)
						} else {
							Ok(false)
						};
					}
					std::thread::sleep(Duration::from_micros(500));
				}
				Err(error) => return Err(error),
			}
		}
		Ok(true)
	}

	/// Takes the picture that is ready.
	unsafe fn take(&mut self) -> Result<Option<Vec<u8>>> {
		unsafe {
			let own = if self.brings { None } else { Some(sample(self.most)?) };
			let mut given = [MFT_OUTPUT_DATA_BUFFER {
				pSample: ManuallyDrop::new(own),
				..Default::default()
			}];
			let mut status = 0;
			let result = self.transform.ProcessOutput(0, &mut given, &mut status);
			let [given] = given;
			let coded = ManuallyDrop::into_inner(given.pSample);
			drop(ManuallyDrop::into_inner(given.pEvents));
			match result {
				Ok(()) => {}
				Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
				Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
					self.transform
						.SetOutputType(0, &self.transform.GetOutputAvailableType(0, 0)?, 0)?;
					return self.take();
				}
				Err(error) => return Err(error),
			}
			let Some(coded) = coded else { return Ok(None) };
			let memory = coded.ConvertToContiguousBuffer()?;
			let (mut bytes, mut length) = (std::ptr::null_mut(), 0);
			memory.Lock(&mut bytes, None, Some(&mut length))?;
			let mut data = std::slice::from_raw_parts(bytes, length as usize).to_vec();
			memory.Unlock()?;
			if coded.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 && !starts_with_parameters(&data) {
				if self.parameters.is_empty() {
					self.parameters = self.stream_parameters()?;
				}
				data.splice(0..0, self.parameters.iter().copied());
			}
			Ok(Some(data).filter(|data| !data.is_empty()))
		}
	}

	/// The parameter sets of an encoder that gives them apart from its pictures.
	unsafe fn stream_parameters(&self) -> Result<Vec<u8>> {
		unsafe {
			let about = self.transform.GetOutputCurrentType(0)?;
			let mut bytes = vec![0; about.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
			about.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut bytes, None)?;
			Ok(bytes)
		}
	}
}

/// What an encoder said and nobody waited for yet: it may ask for the next picture before it gives the last.
#[derive(Default)]
struct Said {
	needs_input: u32,
	has_output: u32,
}

impl Said {
	fn of(&mut self, what: i32) -> Option<&mut u32> {
		if what == METransformNeedInput.0 {
			Some(&mut self.needs_input)
		} else if what == METransformHaveOutput.0 {
			Some(&mut self.has_output)
		} else {
			None
		}
	}

	fn note(&mut self, what: u32) {
		if let Some(count) = self.of(what as i32) {
			*count += 1;
		}
	}

	/// Whether it said `what`, which then counts no more.
	fn take(&mut self, what: MF_EVENT_TYPE) -> bool {
		let Some(count) = self.of(what.0) else { return false };
		let said = *count > 0;
		*count -= u32::from(said);
		said
	}
}

impl Drop for Encoder {
	fn drop(&mut self) {
		unsafe {
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
			let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
			// A graphics card's encoder keeps threads of its own until it is told.
			if let Ok(ending) = self.transform.cast::<IMFShutdown>() {
				let _ = ending.Shutdown();
			}
		}
	}
}

/// Whether Annex B `data` starts with parameter sets: H.264's 7, HEVC's 32, an access unit's mark before them or not.
fn starts_with_parameters(data: &[u8]) -> bool {
	let units = data
		.windows(4)
		.enumerate()
		.filter(|(_, bytes)| bytes[..3] == [0, 0, 1])
		.map(|(_, bytes)| bytes[3]);
	units.take(3).any(|first| first & 0x1f == 7 || first >> 1 & 0x3f == 32)
}

/// The Windows error with its HRESULT, so a refusal says what failed rather than only `no video encoder`.
pub fn windows_error(error: &windows::core::Error) -> String {
	format!("{} ({:#010x})", error.message(), error.code().0)
}

/// The friendly name of a Media Foundation encoder, where Windows provides one.
fn candidate_name(candidate: &IMFActivate) -> Option<String> {
	unsafe {
		let length = candidate.GetStringLength(&MFT_FRIENDLY_NAME_Attribute).ok()? as usize;
		let mut buffer = vec![0; length + 1];
		let mut written: u32 = 0;
		candidate
			.GetString(
				&MFT_FRIENDLY_NAME_Attribute,
				&mut buffer,
				Some(&mut written as *mut u32),
			)
			.ok()?;
		let used = (written as usize).min(buffer.len());
		let name = String::from_utf16_lossy(&buffer[..used]).trim().to_owned();
		(!name.is_empty()).then_some(name)
	}
}

/// The encoders of this computer for `codec`: the graphics card's, or those of the processor.
fn candidates(codec: Codec, hardware: bool) -> Result<Vec<IMFActivate>> {
	let wanted = MFT_REGISTER_TYPE_INFO {
		guidMajorType: MFMediaType_Video,
		guidSubtype: codec.subtype(),
	};
	// Both synchronous and asynchronous Media Foundation encoders can be software. Asking for sync alone misses
	// Microsoft's async encoders, and a hardware enumeration error must not stop the software search.
	let kind = if hardware {
		MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SYNCMFT.0
	} else {
		MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SYNCMFT.0
	};
	let mut found: *mut Option<IMFActivate> = std::ptr::null_mut();
	let mut count = 0;
	unsafe {
		let flags = MFT_ENUM_FLAG(kind | MFT_ENUM_FLAG_SORTANDFILTER.0);
		MFTEnumEx(
			MFT_CATEGORY_VIDEO_ENCODER,
			flags,
			None,
			Some(&wanted),
			&mut found,
			&mut count,
		)?;
		let all = (0..count as usize)
			.filter_map(|at| std::ptr::read(found.add(at)))
			.collect();
		CoTaskMemFree(Some(found.cast()));
		Ok(all)
	}
}

/// A type of video: `subtype` at a size, its colours those of BT.709 in video's range.
fn described(subtype: GUID, (width, height): (u32, u32)) -> Result<IMFMediaType> {
	unsafe {
		let about = MFCreateMediaType()?;
		about.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
		about.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
		about.SetUINT64(&MF_MT_FRAME_SIZE, u64::from(width) << 32 | u64::from(height))?;
		about.SetUINT64(&MF_MT_FRAME_RATE, PICTURES << 32 | 1)?;
		about.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, 1 << 32 | 1)?;
		about.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
		about.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
		// Stills are sRGB: the video has to say the same, or the two differ in colour where they meet.
		about.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_sRGB.0 as u32)?;
		about.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
		about.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
		Ok(about)
	}
}

/// A sample with room for `size` bytes.
unsafe fn sample(size: u32) -> Result<IMFSample> {
	unsafe {
		let sample = MFCreateSample()?;
		sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
		Ok(sample)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_encoder_may_ask_for_the_next_picture_before_it_gives_the_last() {
		let mut said = Said::default();
		for what in [
			METransformNeedInput,
			METransformNeedInput,
			METransformHaveOutput,
			MEError,
		] {
			said.note(what.0 as u32);
		}
		assert!(said.take(METransformNeedInput));
		assert!(said.take(METransformHaveOutput));
		assert!(!said.take(METransformHaveOutput));
		assert!(said.take(METransformNeedInput));
		assert!(!said.take(METransformNeedInput));
	}
}
