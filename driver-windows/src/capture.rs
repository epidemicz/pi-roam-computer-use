//! The screen as Windows composes it (Desktop Duplication, or GDI without a DXGI output): the newest picture and which
//! rectangles are new, the pointer drawn into it. No border is shown and nothing on the screen notices.

use windows::Win32::Foundation::{HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
	D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
	D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
	ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
	DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
	CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
	DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
	DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
	IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
	BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDCW, CreateDIBSection,
	DEVMODEW, DIB_RGB_COLORS, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_MIRRORING_DRIVER, DISPLAY_DEVICE_PRIMARY_DEVICE,
	DISPLAY_DEVICEW, DMDO_90, DMDO_270, DeleteDC, DeleteObject, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW,
	EnumDisplaySettingsExW, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
	CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HICON, ICONINFO,
	MONITORINFOF_PRIMARY,
};
use windows::core::{Interface, PCWSTR, Result};

use crate::changes::{Rect, differing};
use crate::clock;
use crate::pixels::Pixels;

/// The DXGI objects for a display, when Windows offers them.
struct DxgiDisplay {
	adapter: IDXGIAdapter1,
	output: IDXGIOutput1,
}

/// A display of this computer.
pub struct Display {
	/// Its number in answers: its place in Windows' list.
	pub id: u32,
	pub name: String,
	/// Where it is on the desktop, in pixels.
	pub area: RECT,
	pub main: bool,
	/// The name GDI uses for this display, including its terminating zero.
	device: Vec<u16>,
	dxgi: Option<DxgiDisplay>,
	turned: bool,
}

/// The displays in use, the main one first.
pub fn displays() -> Vec<Display> {
	let mut found = Vec::new();
	unsafe {
		if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
			for adapter in (0..).map_while(|at| factory.EnumAdapters1(at).ok()) {
				for output in (0..).map_while(|at| adapter.EnumOutputs(at).ok()) {
					let (Ok(about), Ok(output)) = (output.GetDesc(), output.cast::<IDXGIOutput1>()) else {
						continue;
					};
					if !about.AttachedToDesktop.as_bool() {
						continue;
					}
					let straight =
						[DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED].contains(&about.Rotation);
					found.push(Display {
						id: found.len() as u32,
						name: monitor_name(&about.DeviceName),
						area: about.DesktopCoordinates,
						main: is_main(about.Monitor),
						device: wide_name(&about.DeviceName),
						dxgi: Some(DxgiDisplay {
							adapter: adapter.clone(),
							output,
						}),
						turned: !straight,
					});
				}
			}
		}
	}
	// A headless desktop can have no DXGI output. GDI still names its displays.
	if found.is_empty() {
		found = gdi_displays();
	}
	found.sort_by_key(|display| !display.main);
	found
}

/// Displays through GDI, for a desktop without a DXGI output.
fn gdi_displays() -> Vec<Display> {
	let mut found = Vec::new();
	unsafe {
		for at in 0.. {
			let mut about = DISPLAY_DEVICEW {
				cb: size_of::<DISPLAY_DEVICEW>() as u32,
				..Default::default()
			};
			if !EnumDisplayDevicesW(PCWSTR::null(), at, &mut about, 0).as_bool() {
				break;
			}
			if !about.StateFlags.contains(DISPLAY_DEVICE_ACTIVE)
				|| about.StateFlags.contains(DISPLAY_DEVICE_MIRRORING_DRIVER)
			{
				continue;
			}
			let device = wide_name(&about.DeviceName);
			let mut mode = DEVMODEW {
				dmSize: size_of::<DEVMODEW>() as u16,
				dmDriverExtra: 0,
				..Default::default()
			};
			if !EnumDisplaySettingsExW(
				PCWSTR(device.as_ptr()),
				ENUM_CURRENT_SETTINGS,
				&mut mode,
				Default::default(),
			)
			.as_bool()
			{
				continue;
			}
			let (Ok(width), Ok(height)) = (i32::try_from(mode.dmPelsWidth), i32::try_from(mode.dmPelsHeight)) else {
				continue;
			};
			if width <= 0 || height <= 0 {
				continue;
			}
			let position = mode.Anonymous1.Anonymous2.dmPosition;
			let orientation = mode.Anonymous1.Anonymous2.dmDisplayOrientation;
			found.push(Display {
				id: found.len() as u32,
				name: monitor_name(&about.DeviceName),
				area: RECT {
					left: position.x,
					top: position.y,
					right: position.x.saturating_add(width),
					bottom: position.y.saturating_add(height),
				},
				main: about.StateFlags.contains(DISPLAY_DEVICE_PRIMARY_DEVICE),
				device,
				dxgi: None,
				turned: orientation == DMDO_90 || orientation == DMDO_270,
			});
		}
	}
	found
}

/// A wide string with the zero its Windows API expects.
fn wide_name(name: &[u16]) -> Vec<u16> {
	let end = name.iter().position(|unit| *unit == 0).unwrap_or(name.len());
	let mut name = name[..end].to_vec();
	name.push(0);
	name
}

fn is_main(monitor: HMONITOR) -> bool {
	let mut about = MONITORINFO {
		cbSize: size_of::<MONITORINFO>() as u32,
		..Default::default()
	};
	unsafe { GetMonitorInfoW(monitor, &mut about) }.as_bool() && about.dwFlags & MONITORINFOF_PRIMARY != 0
}

/// The name of the monitor on a display, else the display's own.
fn monitor_name(device: &[u16; 32]) -> String {
	let mut about = DISPLAY_DEVICEW {
		cb: size_of::<DISPLAY_DEVICEW>() as u32,
		..Default::default()
	};
	let named = unsafe { EnumDisplayDevicesW(PCWSTR(device.as_ptr()), 0, &mut about, 0) }.as_bool();
	let units: &[u16] = if named { &about.DeviceString } else { device };
	String::from_utf16_lossy(units).trim_end_matches('\0').to_owned()
}

/// Why there is no new picture.
pub enum Missing {
	/// Nothing changed in the time given.
	Quiet,
	/// The display shows something else now: another size, the lock screen, an administrator's prompt.
	Lost,
}

/// What a wait for the next picture brought: where it is new.
pub type Next = std::result::Result<Vec<Rect>, Missing>;

/// A display being captured through Desktop Duplication.
struct DxgiCapture {
	duplication: IDXGIOutputDuplication,
	context: ID3D11DeviceContext,
	/// Where a picture goes to be read by the processor.
	shared: ID3D11Texture2D,
	/// The screen without its pointer, and with it.
	bare: Pixels,
	pub shown: Pixels,
	pointer: Pointer,
	/// Nothing has come yet: the first picture is new everywhere.
	first: bool,
	/// When this capture started, for deciding whether DXGI is producing no picture at all.
	first_since: std::time::Instant,
	/// When the newest picture came, by the computer's clock in microseconds.
	pub at: u64,
}

impl DxgiCapture {
	/// Starts capturing through Desktop Duplication.
	fn start(dxgi: &DxgiDisplay) -> Result<Self> {
		unsafe {
			let (mut device, mut context) = (None::<ID3D11Device>, None);
			D3D11CreateDevice(
				&dxgi.adapter,
				D3D_DRIVER_TYPE_UNKNOWN,
				HMODULE::default(),
				D3D11_CREATE_DEVICE_BGRA_SUPPORT,
				None,
				D3D11_SDK_VERSION,
				Some(&mut device),
				None,
				Some(&mut context),
			)?;
			let (device, context) = (device.unwrap(), context.unwrap());
			let duplication = dxgi.output.DuplicateOutput(&device)?;
			let mode = duplication.GetDesc().ModeDesc;
			let about = D3D11_TEXTURE2D_DESC {
				Width: mode.Width,
				Height: mode.Height,
				MipLevels: 1,
				ArraySize: 1,
				Format: DXGI_FORMAT_B8G8R8A8_UNORM,
				SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
				Usage: D3D11_USAGE_STAGING,
				CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
				..Default::default()
			};
			let mut shared = None;
			device.CreateTexture2D(&about, None, Some(&mut shared))?;
			let picture = Pixels::new(mode.Width as usize, mode.Height as usize);
			Ok(DxgiCapture {
				duplication,
				context,
				shared: shared.unwrap(),
				bare: picture.clone(),
				shown: picture,
				pointer: Pointer::default(),
				first: true,
				first_since: std::time::Instant::now(),
				at: 0,
			})
		}
	}

	/// Waits up to `patience` milliseconds for the next picture.
	pub fn next(&mut self, patience: u32) -> Next {
		let mut about = DXGI_OUTDUPL_FRAME_INFO::default();
		let mut picture = None;
		unsafe {
			if let Err(error) = self.duplication.AcquireNextFrame(patience, &mut about, &mut picture) {
				return Err(if error.code() == DXGI_ERROR_WAIT_TIMEOUT {
					Missing::Quiet
				} else {
					Missing::Lost
				});
			}
			// Never back: one of the pointer alone may be later than the screen's after it, and a viewer drops what is older.
			let at = clock::micros(Some(about.LastPresentTime.max(about.LastMouseUpdateTime)));
			self.at = self.at.max(at);
			let read = self.read(&about, picture.as_ref());
			let released = self.duplication.ReleaseFrame();
			match (read, released) {
				(Ok(rectangles), Ok(())) => Ok(rectangles),
				(Err(error), _) if error.code() != DXGI_ERROR_ACCESS_LOST => {
					eprintln!("computer-use: a picture was lost: {error:?}");
					Err(Missing::Lost)
				}
				_ => Err(Missing::Lost),
			}
		}
	}

	/// Takes over what is new in a picture; answers where.
	unsafe fn read(&mut self, about: &DXGI_OUTDUPL_FRAME_INFO, picture: Option<&IDXGIResource>) -> Result<Vec<Rect>> {
		let mut new = Vec::new();
		unsafe {
			if let Some(picture) = picture
				&& (about.LastPresentTime != 0 || self.first)
			{
				new = if self.first {
					vec![self.bare.whole()]
				} else {
					self.named(about)?
				};
				self.first = false;
				self.copy(&picture.cast()?, &new)?;
			}
			let before = self.pointer.place();
			if about.PointerShapeBufferSize > 0 {
				self.pointer.shape(&self.duplication, about.PointerShapeBufferSize)?;
			}
			if about.LastMouseUpdateTime != 0 {
				self.pointer.at = about
					.PointerPosition
					.Visible
					.as_bool()
					.then_some(about.PointerPosition.Position);
			}
			let pointers = [before, self.pointer.place()].into_iter().flatten();
			let pointers: Vec<Rect> = pointers.map(|place| place.within(&self.bare.whole())).collect();
			new.extend(pointers.into_iter().filter(|place| !place.is_empty()));
		}
		for area in &new {
			self.shown.take(&self.bare, area);
		}
		self.pointer.draw(&mut self.shown);
		Ok(new)
	}

	/// The rectangles Windows names as new: drawn, or moved there from elsewhere.
	unsafe fn named(&self, about: &DXGI_OUTDUPL_FRAME_INFO) -> Result<Vec<Rect>> {
		let whole = self.bare.whole();
		if about.TotalMetadataBufferSize == 0 {
			return Ok(vec![whole]);
		}
		let bytes = about.TotalMetadataBufferSize;
		let mut found = Vec::new();
		unsafe {
			let mut moved = vec![
				Default::default();
				bytes as usize / size_of::<windows::Win32::Graphics::Dxgi::DXGI_OUTDUPL_MOVE_RECT>()
					+ 1
			];
			let mut used = 0;
			self.duplication
				.GetFrameMoveRects(size_of_val(&moved[..]) as u32, moved.as_mut_ptr(), &mut used)?;
			let count = used as usize / size_of_val(&moved[0]);
			found.extend(moved[..count].iter().map(|moved| moved.DestinationRect));
			let mut drawn = vec![RECT::default(); bytes as usize / size_of::<RECT>() + 1];
			self.duplication
				.GetFrameDirtyRects(size_of_val(&drawn[..]) as u32, drawn.as_mut_ptr(), &mut used)?;
			found.extend(&drawn[..used as usize / size_of::<RECT>()]);
		}
		let rectangles = found
			.iter()
			.map(|area| Rect::new(area.left, area.top, area.right, area.bottom).within(&whole));
		Ok(rectangles.filter(|area| !area.is_empty()).collect())
	}

	/// Copies `areas` of the graphics card's picture into memory.
	unsafe fn copy(&mut self, picture: &ID3D11Texture2D, areas: &[Rect]) -> Result<()> {
		unsafe {
			for area in areas {
				let part = D3D11_BOX {
					left: area.left as u32,
					top: area.top as u32,
					front: 0,
					right: area.right as u32,
					bottom: area.bottom as u32,
					back: 1,
				};
				let (x, y) = (part.left, part.top);
				self.context
					.CopySubresourceRegion(&self.shared, 0, x, y, 0, picture, 0, Some(&part));
			}
			let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
			self.context
				.Map(&self.shared, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
			for area in areas {
				let length = area.width() as usize * 4;
				for row in area.top as usize..area.bottom as usize {
					let from = mapped
						.pData
						.cast::<u8>()
						.add(row * mapped.RowPitch as usize + area.left as usize * 4);
					let to = (row * self.bare.width + area.left as usize) * 4;
					self.bare.bytes[to..to + length].copy_from_slice(std::slice::from_raw_parts(from, length));
				}
			}
			self.context.Unmap(&self.shared, 0);
		}
		Ok(())
	}
}

/// A capture through Desktop Duplication, or through GDI when duplication is unavailable.
pub struct Capture {
	inner: CaptureKind,
	/// The GDI name and place, kept so a capture that gives no first DXGI picture can change over.
	display: Display,
}

enum CaptureKind {
	Dxgi(DxgiCapture),
	Gdi(GdiCapture),
}

impl Capture {
	/// Starts capturing `display`; GDI is the fallback when DXGI cannot duplicate it or give a first picture.
	pub fn start(display: Display) -> Result<Self> {
		let mut dxgi_error = None;
		if let Some(dxgi) = &display.dxgi {
			match DxgiCapture::start(dxgi) {
				Ok(capture) => {
					return Ok(Capture {
						inner: CaptureKind::Dxgi(capture),
						display,
					});
				}
				Err(error) => {
					eprintln!(
						"computer-use: Desktop Duplication failed ({}); trying GDI",
						error.message()
					);
					dxgi_error = Some(error);
				}
			}
		}
		match GdiCapture::start(&display) {
			Ok(capture) => Ok(Capture {
				inner: CaptureKind::Gdi(capture),
				display,
			}),
			Err(error) => Err(dxgi_error.unwrap_or(error)),
		}
	}

	/// Whether `display` can be captured: one turned on its side comes lying down.
	pub fn can(display: &Display) -> bool {
		!display.turned
	}

	/// Waits up to `patience` milliseconds for the next picture.
	pub fn next(&mut self, patience: u32) -> Next {
		let next = match &mut self.inner {
			CaptureKind::Dxgi(capture) => capture.next(patience),
			CaptureKind::Gdi(capture) => capture.next(patience),
		};
		let fallback = match &self.inner {
			CaptureKind::Dxgi(capture) => {
				capture.first
					&& (matches!(&next, Err(Missing::Lost))
						|| matches!(&next, Err(Missing::Quiet))
							&& capture.first_since.elapsed() >= std::time::Duration::from_millis(1500))
			}
			CaptureKind::Gdi(_) => false,
		};
		if !fallback {
			return next;
		}
		eprintln!("computer-use: Desktop Duplication gave no first picture; trying GDI");
		match GdiCapture::start(&self.display) {
			Ok(capture) => {
				self.inner = CaptureKind::Gdi(capture);
				self.next(patience)
			}
			Err(error) => {
				eprintln!("computer-use: GDI fallback failed: {error:?}");
				Err(Missing::Lost)
			}
		}
	}

	pub fn shown(&self) -> &Pixels {
		match &self.inner {
			CaptureKind::Dxgi(capture) => &capture.shown,
			CaptureKind::Gdi(capture) => &capture.shown,
		}
	}

	pub fn at(&self) -> u64 {
		match &self.inner {
			CaptureKind::Dxgi(capture) => capture.at,
			CaptureKind::Gdi(capture) => capture.at,
		}
	}
}

/// A full-screen GDI capture. The DIB is top-down and blue first, like `Pixels`.
struct GdiCapture {
	screen: HDC,
	context: HDC,
	bitmap: HBITMAP,
	old: HGDIOBJ,
	/// Where this display sits in the desktop, for the cursor's screen coordinates.
	area: RECT,
	bits: *mut u8,
	/// The last picture, for finding what changed without DXGI's dirty rectangles.
	previous: Pixels,
	shown: Pixels,
	first: bool,
	at: u64,
}

impl GdiCapture {
	fn start(display: &Display) -> Result<Self> {
		unsafe {
			let screen = CreateDCW(PCWSTR::null(), PCWSTR(display.device.as_ptr()), PCWSTR::null(), None);
			if screen.is_invalid() {
				return Err(windows::core::Error::from_thread());
			}
			let context = CreateCompatibleDC(Some(screen));
			if context.is_invalid() {
				let _ = DeleteDC(screen);
				return Err(windows::core::Error::from_thread());
			}
			let width = display.area.right.saturating_sub(display.area.left);
			let height = display.area.bottom.saturating_sub(display.area.top);
			if width <= 0 || height <= 0 {
				let _ = DeleteDC(context);
				let _ = DeleteDC(screen);
				return Err(windows::core::Error::from_hresult(
					windows::Win32::Foundation::E_INVALIDARG,
				));
			}
			let picture = Pixels::new(width as usize, height as usize);
			let info = BITMAPINFO {
				bmiHeader: BITMAPINFOHEADER {
					biSize: size_of::<BITMAPINFOHEADER>() as u32,
					biWidth: width,
					// A negative height makes the rows top-down.
					biHeight: -height,
					biPlanes: 1,
					biBitCount: 32,
					biCompression: BI_RGB.0,
					biSizeImage: picture.bytes.len() as u32,
					..Default::default()
				},
				..Default::default()
			};
			let mut bits = std::ptr::null_mut();
			let bitmap = match CreateDIBSection(Some(context), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
				Ok(bitmap) => bitmap,
				Err(error) => {
					let _ = DeleteDC(context);
					let _ = DeleteDC(screen);
					return Err(error);
				}
			};
			if bits.is_null() {
				let _ = DeleteObject(bitmap.into());
				let _ = DeleteDC(context);
				let _ = DeleteDC(screen);
				return Err(windows::core::Error::from_thread());
			}
			let old = SelectObject(context, bitmap.into());
			if old.is_invalid() {
				let _ = DeleteObject(bitmap.into());
				let _ = DeleteDC(context);
				let _ = DeleteDC(screen);
				return Err(windows::core::Error::from_thread());
			}
			Ok(GdiCapture {
				screen,
				context,
				bitmap,
				old,
				area: display.area,
				bits: bits.cast::<u8>(),
				previous: picture.clone(),
				shown: picture,
				first: true,
				at: 0,
			})
		}
	}

	/// Copies the composed screen and names the squares that changed.
	unsafe fn read(&mut self) -> Result<Vec<Rect>> {
		unsafe {
			BitBlt(
				self.context,
				0,
				0,
				self.shown.width as i32,
				self.shown.height as i32,
				Some(self.screen),
				0,
				0,
				SRCCOPY | CAPTUREBLT,
			)?;
		}
		// GDI copies the desktop, not the cursor. Draw it into this memory bitmap only.
		self.draw_pointer();
		let bits = unsafe { std::slice::from_raw_parts(self.bits, self.shown.bytes.len()) };
		self.shown.bytes.copy_from_slice(bits);
		let new = if self.first {
			self.first = false;
			vec![self.shown.whole()]
		} else {
			differing(
				&self.shown.bytes,
				&self.previous.bytes,
				self.shown.width * 4,
				&[self.shown.whole()],
			)
		};
		self.previous.clone_from(&self.shown);
		self.at = clock::micros(None);
		Ok(new)
	}

	/// Draws the visible cursor at its hotspot, without changing the screen itself.
	fn draw_pointer(&self) {
		unsafe {
			let mut about = CURSORINFO {
				cbSize: size_of::<CURSORINFO>() as u32,
				..Default::default()
			};
			if GetCursorInfo(&mut about).is_err() || about.flags.0 & CURSOR_SHOWING.0 == 0 || about.hCursor.is_invalid()
			{
				return;
			}
			let cursor = HICON(about.hCursor.0);
			let mut icon = ICONINFO::default();
			let (hotspot_x, hotspot_y) = if GetIconInfo(cursor, &mut icon).is_ok() {
				let at = (icon.xHotspot as i32, icon.yHotspot as i32);
				// GetIconInfo returns bitmaps that the caller must release.
				let _ = DeleteObject(icon.hbmMask.into());
				let _ = DeleteObject(icon.hbmColor.into());
				at
			} else {
				(0, 0)
			};
			let _ = DrawIconEx(
				self.context,
				about.ptScreenPos.x - self.area.left - hotspot_x,
				about.ptScreenPos.y - self.area.top - hotspot_y,
				cursor,
				0,
				0,
				0,
				None,
				DI_NORMAL,
			);
		}
	}

	fn next(&mut self, patience: u32) -> Next {
		std::thread::sleep(std::time::Duration::from_millis(u64::from(patience)));
		match unsafe { self.read() } {
			Ok(new) => Ok(new),
			Err(error) => {
				eprintln!("computer-use: GDI screen capture failed: {error:?}");
				Err(Missing::Lost)
			}
		}
	}
}

impl Drop for GdiCapture {
	fn drop(&mut self) {
		unsafe {
			let _ = SelectObject(self.context, self.old);
			let _ = DeleteObject(self.bitmap.into());
			let _ = DeleteDC(self.context);
			let _ = DeleteDC(self.screen);
		}
	}
}

/// The pointer: Windows hands it over apart from the screen where the graphics card draws it.
#[derive(Default)]
struct Pointer {
	at: Option<POINT>,
	about: DXGI_OUTDUPL_POINTER_SHAPE_INFO,
	shape: Vec<u8>,
}

impl Pointer {
	unsafe fn shape(&mut self, from: &IDXGIOutputDuplication, size: u32) -> Result<()> {
		self.shape.resize(size as usize, 0);
		let mut used = 0;
		unsafe { from.GetFramePointerShape(size, self.shape.as_mut_ptr().cast(), &mut used, &mut self.about) }
	}

	/// A monochrome shape holds two pictures, one below the other.
	fn height(&self) -> usize {
		let high = self.about.Height as usize;
		if self.is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0) || self.is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0) {
			high
		} else {
			high / 2
		}
	}

	fn is(&self, kind: i32) -> bool {
		self.about.Type == kind as u32
	}

	fn place(&self) -> Option<Rect> {
		let at = self.at.filter(|_| !self.shape.is_empty())?;
		Some(Rect::new(
			at.x,
			at.y,
			at.x + self.about.Width as i32,
			at.y + self.height() as i32,
		))
	}

	fn draw(&self, on: &mut Pixels) {
		let Some(place) = self.place() else { return };
		let seen = place.within(&on.whole());
		for y in seen.top..seen.bottom {
			for x in seen.left..seen.right {
				let at = (y as usize * on.width + x as usize) * 4;
				let pixel: &mut [u8] = &mut on.bytes[at..at + 3];
				self.blend(pixel, (x - place.left) as usize, (y - place.top) as usize);
			}
		}
	}

	/// Draws the pointer's pixel at `x`, `y` over one of the screen.
	fn blend(&self, pixel: &mut [u8], x: usize, y: usize) {
		let pitch = self.about.Pitch as usize;
		if self.is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0) {
			let own = &self.shape[y * pitch + x * 4..][..4];
			let cover = u32::from(own[3]);
			for channel in 0..3 {
				let mixed = u32::from(own[channel]) * cover + u32::from(pixel[channel]) * (255 - cover);
				pixel[channel] = ((mixed + 127) / 255) as u8;
			}
		} else if self.is(DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0) {
			let own = &self.shape[y * pitch + x * 4..][..4];
			for channel in 0..3 {
				pixel[channel] = if own[3] == 0 {
					own[channel]
				} else {
					pixel[channel] ^ own[channel]
				};
			}
		} else {
			let bit = |row: usize| self.shape[row * pitch + x / 8] >> (7 - x % 8) & 1 != 0;
			let (keep, turn) = (bit(y), bit(y + self.height()));
			for channel in pixel {
				*channel = if keep { *channel } else { 0 } ^ if turn { 255 } else { 0 };
			}
		}
	}
}
