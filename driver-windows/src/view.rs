//! The live view: a display as video, for one viewer. Windows gives a picture only when something changed. What changed
//! goes out as video at once; where it has been quiet for a moment the same place follows as a lossless still, as video
//! smears small coloured text. A viewer that falls behind gets no more until it caught up, then the newest picture:
//! nothing piles up.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

use crate::apps::front_process;
use crate::awake;
use crate::capture::{Capture, Display, displays};
use crate::caret;
use crate::changes::{Rect, SoftPlaces, joined};
use crate::encode::{Codec, Encoder, Media, StartError, windows_error};
use crate::input;
use crate::line::{Budget, Line};
use crate::pixels::{Pixels, Scaler, to_nv12};
use crate::pointer;
use crate::queue::{Area, Grip, Lost, News as Hand, Tell};
use crate::screens::{News, Screen, Waker};
use crate::screenshot::{Picture, png};
use crate::session::elevated_above;
use crate::system::{desktop_shown, need_desktop};
use crate::turn;
use crate::wire::{Encoding, Failure, Fields, Output, Request, failure, fields, kind};

/// How long a place is quiet before it is sent sharp.
const QUIET: Duration = Duration::from_millis(250);
/// The longest it has to be, where what moves does so slowly.
const LONGEST_QUIET: Duration = Duration::from_millis(450);
/// The largest still, in pixels: a picture of the screen shows whole in many of them, and nothing waits long for one.
const STILL: i32 = 96_000;
/// How often the pointer is looked at.
const POINTER: Duration = Duration::from_millis(150);
/// The number of PNG in a picture's header.
const PNG: u8 = 16;

/// What all streams together may still send.
static BUDGET: Mutex<Budget> = Mutex::new(Budget::new());

/// The streams running, by the id of the request that started each.
#[derive(Clone, Default)]
pub struct Views(Arc<Mutex<BTreeMap<u32, View>>>);

/// A running stream: what reaches it from outside.
struct View {
	mail: Arc<Mutex<Mail>>,
	display: u32,
	grip: Arc<Grip>,
	/// Has the stream look at once at what its viewer says.
	waker: Waker,
	thread: JoinHandle<()>,
}

/// What a viewer said since the stream last looked.
#[derive(Default)]
struct Mail {
	feedback: Option<Feedback>,
	/// When that came.
	heard: Option<Instant>,
	stop: bool,
}

/// What a viewer has drawn, wants and shows.
#[derive(Clone, Copy, Default)]
struct Feedback {
	video: u32,
	still: u32,
	wants_key: bool,
	wants_sharp: bool,
	/// The pixels it shows the picture in; 0 while it does not say.
	size: (u32, u32),
}

impl Feedback {
	fn read(body: &[u8]) -> Option<Self> {
		let long = |at: usize| Some(u32::from_le_bytes(body.get(at..at + 4)?.try_into().ok()?));
		let short = |at: usize| Some(u32::from(u16::from_le_bytes(body.get(at..at + 2)?.try_into().ok()?)));
		let flags = *body.get(8)?;
		// The kilobits a second it may use: what the line carries shows by itself.
		long(14)?;
		Some(Feedback {
			video: long(0)?,
			still: long(4)?,
			wants_key: flags & 1 != 0,
			wants_sharp: flags & 2 != 0,
			size: (short(10)?, short(12)?),
		})
	}
}

impl Views {
	/// The `view` request: starts the stream with the request's own id.
	pub fn start(&self, id: u32, request: &Request, output: &Output) -> Result<Fields, Failure> {
		let codecs: Vec<Codec> = request.codecs.iter().filter_map(|name| Codec::named(name)).collect();
		if codecs.is_empty() {
			return Err(failure("bad_request", "no codec this driver encodes: h264, hevc"));
		}
		// Somebody wants to see it now. One that does not wake at once is asked again once no picture comes. What wakes may
		// be locked.
		let found = awake::wake(1, || !turn::is_over());
		need_desktop()?;
		let there = shown_displays(found);
		let listed = json!(there.iter().map(described).collect::<Vec<_>>());
		let wanted = there
			.iter()
			.find(|display| request.display.is_none_or(|id| id == display.id));
		match wanted {
			Some(display) if Capture::can(display) => {}
			Some(_) => {
				return Err(failure(
					"unsupported",
					"this display is turned on its side: only straight ones can be seen",
				));
			}
			None if found == awake::Found::Asleep => return Err(failure("failed", awake::ASLEEP)),
			None => {
				let gone = failure("no_display", "this computer has no such display now");
				return Err(gone.with(fields(json!({ "displays": listed }))));
			}
		}
		let display = wanted.map_or(0, |display| display.id);
		let mail = Arc::new(Mutex::new(Mail::default()));
		let size = (request.width.unwrap_or(0), request.height.unwrap_or(0));
		let (started, start) = mpsc::channel();
		let grip = Arc::new(Grip::new(teller(id, output.clone())));
		let (own, own_grip, said) = (mail.clone(), grip.clone(), output.clone());
		let wanted = Wanted {
			id,
			display,
			codecs,
			encoding: request.encoding,
			viewer: size,
			grip: own_grip,
		};
		let thread = std::thread::spawn(move || run(&wanted, &own, &said, &started));
		let (mut answer, waker) = start
			.recv()
			.unwrap_or_else(|_| Err(failure("failed", "the view ended as it started")))?;
		answer.insert("displays".into(), listed);
		let view = View {
			mail,
			display,
			grip,
			waker,
			thread,
		};
		let mut views = self.0.lock().unwrap();
		// Taken back while it started: whoever did so finds it here, or this finds that it was.
		if turn::is_over() {
			drop(views);
			view.end();
			return Err(turn::stopped());
		}
		views.insert(id, view);
		Ok(answer)
	}

	/// The `unview` request: nothing of the viewer counts from now on. `done` is called once nothing is captured any more,
	/// by a thread that waits for that.
	pub fn stop(&self, request: &Request, done: impl FnOnce() + Send + 'static) {
		let view = request.stream.and_then(|id| self.0.lock().unwrap().remove(&id));
		let Some(view) = view else { return done() };
		view.grip.end();
		std::thread::spawn(move || {
			view.end();
			done();
		});
	}

	/// The `control` request: takes a stream's hands back at once, or fetches some, on a thread of its own as that can take
	/// a moment; `done` is called with the answer.
	pub fn control(&self, request: &Request, done: impl FnOnce(Result<Fields, Failure>) + Send + 'static) {
		let gone = || failure("gone", "this stream has ended");
		let found = {
			let views = self.0.lock().unwrap();
			let view = request.stream.and_then(|id| views.get(&id));
			view.filter(|view| !view.grip.is_over())
				.map(|view| (view.grip.clone(), view.display))
		};
		let Some((grip, display)) = found else {
			return done(Err(gone()));
		};
		if !request.on {
			grip.close();
			return done(Ok(fields(json!({ "controls": false }))));
		}
		let asked = grip.asked();
		std::thread::spawn(move || {
			let given = give(&grip, asked, display).and_then(|given| match given {
				true => Ok(fields(json!({ "controls": true }))),
				false if grip.is_over() => Err(gone()),
				false => Err(failure("stopped", "the control was given back")),
			});
			done(given);
		});
	}

	/// Ends every stream, whatever is held down let go before this returns.
	pub fn end(&self) {
		let all = std::mem::take(&mut *self.0.lock().unwrap());
		for view in all.values() {
			view.grip.end();
		}
		input::settle(Duration::from_secs(5));
		all.into_values().for_each(View::end);
	}

	/// Gives stream `id` a viewer's input.
	pub fn input(&self, id: u32, body: Vec<u8>) {
		if let Some(view) = self.0.lock().unwrap().get(&id) {
			view.grip.input(body);
		}
	}

	/// Gives stream `id` a viewer's feedback: the newest counts, but what an older one asked for still stands.
	pub fn feedback(&self, id: u32, body: &[u8]) {
		if let Some(view) = self.0.lock().unwrap().get(&id)
			&& let Some(mut now) = Feedback::read(body)
		{
			let mut mail = view.mail.lock().unwrap();
			if let Some(before) = mail.feedback {
				now.wants_key |= before.wants_key;
				now.wants_sharp |= before.wants_sharp;
			}
			mail.feedback = Some(now);
			mail.heard = Some(Instant::now());
			drop(mail);
			view.waker.wake();
		}
	}
}

impl View {
	/// Ends it, and returns once it captures nothing any more.
	fn end(self) {
		self.grip.end();
		self.mail.lock().unwrap().stop = true;
		let _ = self.thread.join();
	}
}

/// Gives a stream's viewer hands over display `id`, as `input::give` does.
fn give(grip: &Grip, asked: u32, id: u32) -> Result<bool, Failure> {
	need_desktop()?;
	let front = front_process();
	if front != 0 && elevated_above(front) {
		// Not `not_permitted`: there is no permission to give, and a viewer would ask for one.
		let message = "A program run as administrator is in front: Windows takes no input for it from here.";
		return Err(failure("unsupported", message));
	}
	let area = place(id).ok_or_else(|| failure("gone", "the display is gone"))?;
	input::give(grip, asked, area).map_err(|why| failure("failed", format!("{why}: nobody controls it from afar.")))
}

/// The displays. One that has just woken may take a moment to be there again.
fn shown_displays(found: awake::Found) -> Vec<Display> {
	let deadline = Instant::now() + Duration::from_secs(3);
	loop {
		let there = displays();
		if !there.is_empty() || found != awake::Found::Woken || Instant::now() > deadline {
			return there;
		}
		std::thread::sleep(Duration::from_millis(100));
	}
}

/// Where display `id` is on the desktop.
fn place(id: u32) -> Option<Area> {
	let display = displays().into_iter().find(|display| display.id == id)?;
	let area = display.area;
	Some([area.left, area.top, area.right, area.bottom])
}

/// What tells the viewer of stream `id` about its hands.
fn teller(id: u32, output: Output) -> Tell {
	Arc::new(move |news| {
		let news = match news {
			Hand::Used(used) => json!({ "used": used }),
			Hand::Did(count, None) => json!({ "did": count }),
			Hand::Did(count, Some(Lost::Late)) => json!({ "did": count, "late": true }),
			Hand::Did(count, Some(Lost::Refused)) => json!({ "did": count, "late": true, "refused": true }),
			Hand::Gone => json!({ "controls": false }),
			Hand::Ignored => json!({
				"ignored": "no_control",
				"message": "Nobody controls this view: input goes nowhere until control is asked for.",
			}),
		};
		output.send_fields(kind::EVENT, id, fields(news));
	})
}

fn described(display: &Display) -> Value {
	let area = &display.area;
	json!({
		"display": display.id, "name": display.name, "width": area.right - area.left, "height": area.bottom - area.top,
		"main": display.main,
	})
}

/// Why a stream ended without a failure.
enum Ended {
	/// Its viewer, or the end of the input, ended it.
	Asked,
	/// The screen was locked: nothing of it is captured or sent any more, unlocked or not. The viewer asks for a new stream.
	Locked,
}

/// Waits until the screen is unlocked; answers whether anybody still waits for that.
fn wait_unlocked(mail: &Mutex<Mail>) -> bool {
	while !desktop_shown() {
		if mail.lock().unwrap().stop {
			return false;
		}
		std::thread::sleep(Duration::from_millis(100));
	}
	!mail.lock().unwrap().stop
}

/// What a stream is asked to be.
struct Wanted {
	id: u32,
	display: u32,
	/// The viewer's order of preference.
	codecs: Vec<Codec>,
	/// How the encoder is chosen.
	encoding: Encoding,
	/// The pixels the viewer shows it in.
	viewer: (u32, u32),
	grip: Arc<Grip>,
}

/// A refusal with all the encoder attempts that failed.
fn start_failure(error: StartError) -> Failure {
	let StartError { message, attempts } = error;
	failure("unsupported", message).with(fields(json!({ "encoderFailures": attempts })))
}

/// How a stream's start went: what its request answers, and how to wake it.
type Started = Result<(Fields, Waker), Failure>;

/// Runs a stream until it is told to stop; says on `started` how its start went.
fn run(wanted: &Wanted, mail: &Mutex<Mail>, output: &Output, started: &mpsc::Sender<Started>) {
	let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
	let begun = Media::start().map_err(Failure::from).and_then(|media| {
		let stream = Stream::start(wanted, output)?;
		Ok((media, stream))
	});
	match begun {
		Ok((_media, mut stream)) => {
			let _ = started.send(Ok((stream.answer(), stream.screen.waker())));
			if let Some(area) = stream.place {
				let output = output.clone();
				let id = wanted.id;
				let say = move |place: [u16; 2]| output.send_fields(kind::EVENT, id, fields(json!({ "caret": place })));
				caret::watch(wanted.grip.clone(), area, say);
			}
			let ended = stream.serve(mail);
			// Nobody sees any more what hands would do. Its share of the capture goes with it.
			let controlled = wanted.grip.end();
			drop(stream);
			let say = |news| output.send_fields(kind::EVENT, wanted.id, fields(news));
			match ended {
				Ok(Ended::Asked) => {}
				Ok(Ended::Locked) => {
					if controlled {
						say(json!({ "controls": false }));
					}
					say(json!({ "locked": true }));
					if wait_unlocked(mail) {
						say(json!({ "locked": false }));
					}
				}
				Err(failure) => say(json!({ "stopped": failure.message })),
			}
		}
		Err(failure) => {
			let _ = started.send(Err(failure));
		}
	}
}

/// A stream at work.
struct Stream<'a> {
	id: u32,
	codec: Codec,
	/// How the Windows driver chooses a video encoder.
	encoding: Encoding,
	output: &'a Output,
	/// Where the display was when this began.
	place: Option<Area>,
	/// The display, shared with whoever else watches it.
	screen: Screen,
	encoder: Encoder,
	/// The picture as it is sent: at the viewer's size, and as the encoder takes it.
	sent: Pixels,
	frame: Vec<u8>,
	scaler: Scaler,
	/// What the viewer shows it in.
	viewer: (u32, u32),
	/// Where the picture changed since the last video picture, and since each place was last sent sharp.
	changed: Vec<Rect>,
	soft: SoftPlaces,
	wants_key: bool,
	/// When the newest picture came, by the computer's clock in microseconds; 0 before the first.
	captured: u64,
	rhythm: Rhythm,
	/// How many pictures and stills were sent.
	sent_videos: u32,
	sent_stills: u32,
	line: Line,
	/// What was last told of the pointer, and when it was looked at.
	pointer: Option<([u16; 2], &'static str)>,
	pointed: Instant,
}

impl<'a> Stream<'a> {
	fn start(wanted: &Wanted, output: &'a Output) -> Result<Self, Failure> {
		let &Wanted {
			id,
			display,
			viewer,
			encoding,
			..
		} = wanted;
		let screen = Screen::watch(display)?;
		let full = (screen.picture.width, screen.picture.height);
		let size = fitting(full, viewer);
		let now = Instant::now();
		let line = Line::new(now);
		let mut failures: Vec<StartError> = Vec::new();
		for &codec in &wanted.codecs {
			match Encoder::start(codec, (size.0 as u32, size.1 as u32), line.rate(), encoding) {
				Ok(encoder) => {
					return Ok(Stream {
						scaler: Scaler::new(full, size),
						sent: Pixels::new(size.0, size.1),
						frame: vec![0; size.0 * size.1 * 3 / 2],
						changed: Vec::new(),
						soft: SoftPlaces::default(),
						wants_key: true,
						captured: 0,
						rhythm: Rhythm::default(),
						sent_videos: 0,
						sent_stills: 0,
						line,
						pointer: None,
						pointed: now,
						id,
						codec,
						encoding,
						output,
						place: place(display),
						encoder,
						screen,
						viewer,
					});
				}
				Err(error) => failures.push(error),
			}
		}
		if failures.is_empty() {
			return Err(failure("unsupported", "this computer has no video encoder"));
		}
		let message = failures
			.iter()
			.map(|error| error.message.as_str())
			.collect::<Vec<_>>()
			.join("; ");
		let attempts = failures
			.into_iter()
			.flat_map(|error| error.attempts)
			.collect::<Vec<_>>();
		Err(failure("unsupported", message).with(fields(json!({ "encoderFailures": attempts }))))
	}

	/// What the `view` request answers.
	fn answer(&self) -> Fields {
		fields(json!({
			"codec": self.codec.name(), "width": self.sent.width, "height": self.sent.height,
			"hardware": self.encoder.hardware, "system": "windows",
		}))
	}

	/// Sends what the display shows until it is told to stop.
	fn serve(&mut self, mail: &Mutex<Mail>) -> Result<Ended, Failure> {
		loop {
			// Before the mail is read: what comes after that ends the next look.
			self.screen.was_woken();
			let (feedback, heard) = {
				let mut mail = mail.lock().unwrap();
				if mail.stop {
					return Ok(Ended::Asked);
				}
				(mail.feedback.take(), mail.heard.take())
			};
			if let Some(feedback) = feedback {
				self.take(feedback, heard.unwrap_or_else(Instant::now))?;
			}
			if self.look()? {
				// What of the screen still waits to be sent is not sent any more.
				self.output.forget(self.id);
				return Ok(Ended::Locked);
			}
			self.encode()?;
			self.sharpen()?;
			self.point();
		}
	}

	/// How long to wait for the next picture. The viewer's word ends it by itself.
	fn patience(&self) -> Duration {
		const LONGEST: Duration = Duration::from_millis(50);
		if self.captured > 0 && (!self.changed.is_empty() || self.wants_key) && self.line.takes_picture() {
			// The encoder left one out to keep its bit rate, or all streams together sent enough for now.
			return Duration::from_millis(2);
		}
		let next = self
			.soft
			.next_quiet(self.rhythm.quiet(), Instant::now())
			.filter(|_| self.line.takes_still());
		next.unwrap_or(LONGEST).min(LONGEST)
	}

	/// Takes over the next picture, if one comes in time; answers whether the screen was locked instead.
	fn look(&mut self) -> Result<bool, Failure> {
		let new = match self.screen.look(self.patience()) {
			News::Nothing => return Ok(false),
			News::New(new) => new,
			// At another size or in another place a viewer's hands would miss: it asks for another stream.
			News::Anew if place(self.screen.display) != self.place => {
				return Err(failure("failed", "The display was changed."));
			}
			News::Anew => vec![self.screen.picture.whole()],
			News::Locked => return Ok(true),
			News::Over(why) => return Err(failure("failed", why)),
		};
		self.captured = self.screen.at;
		self.rhythm.beats(Instant::now());
		let mut reached = Vec::new();
		for area in &new {
			let place = self.scaler.reach(area);
			self.scaler.scale(&self.screen.picture, &mut self.sent, &place);
			to_nv12(&self.sent, &place, &mut self.frame);
			reached.push(place);
		}
		self.changed = joined([std::mem::take(&mut self.changed), reached].concat());
		Ok(false)
	}

	fn say(&self, news: Value) {
		self.output.send_fields(kind::EVENT, self.id, fields(news));
	}

	/// Sends the newest picture as video, unless the viewer is behind or has it already.
	fn encode(&mut self) -> Result<(), Failure> {
		// Before the first picture there is nothing to show.
		let nothing = self.captured == 0 || self.changed.is_empty() && !self.wants_key;
		if nothing || !self.line.takes_picture() || !BUDGET.lock().unwrap().takes_picture(Instant::now()) {
			return Ok(());
		}
		let key = std::mem::take(&mut self.wants_key);
		let changed = std::mem::take(&mut self.changed);
		let new = if key { vec![self.sent.whole()] } else { changed };
		let encoded = self.encoder.encode(&self.frame, self.captured, key);
		let data = match encoded {
			Ok(data) => data,
			Err(error) if self.encoding == Encoding::Auto && self.encoder.hardware => {
				let hardware = windows_error(&error);
				let software = match Encoder::start(
					self.codec,
					(self.sent.width as u32, self.sent.height as u32),
					self.line.rate(),
					Encoding::Software,
				) {
					Ok(encoder) => encoder,
					Err(fallback) => {
						let StartError { message, attempts } = fallback;
						return Err(failure(
							"failed",
							format!(
								"hardware encoding failed: {hardware}; software fallback could not start: {message}"
							),
						)
						.with(fields(json!({ "encoderFailures": attempts }))));
					}
				};
				self.encoder = software;
				self.encoder.encode(&self.frame, self.captured, key).map_err(|error| {
					failure(
						"failed",
						format!(
							"hardware encoding failed: {hardware}; software encoding failed: {}",
							windows_error(&error)
						),
					)
				})?
			}
			Err(error) => {
				let kind = if self.encoder.hardware { "hardware" } else { "software" };
				return Err(failure(
					"failed",
					format!(
						"{kind} encoding failed for {}: {}",
						self.codec.name(),
						windows_error(&error)
					),
				));
			}
		};
		let Some(data) = data else {
			// Left out to keep the bit rate: the next has to show it too.
			self.wants_key = key;
			self.changed = new;
			return Ok(());
		};
		let now = Instant::now();
		self.soft.add(&new, now);
		self.sent_videos += 1;
		let mut body = self.header(self.sent_videos, self.codec as u8, key, &new);
		body.extend_from_slice(&data);
		self.line.sends_video(self.sent_videos, body.len(), now);
		BUDGET.lock().unwrap().sends(body.len(), now);
		self.output.send(kind::VIDEO, self.id, body);
		Ok(())
	}

	/// Sends the next place sharp that has been quiet for a moment, as long as the line holds more. What was captured
	/// meanwhile comes before the one after it.
	fn sharpen(&mut self) -> Result<(), Failure> {
		if !self.changed.is_empty() || self.wants_key || !self.line.takes_still() {
			return Ok(());
		}
		if !BUDGET.lock().unwrap().takes_still(Instant::now()) {
			return Ok(());
		}
		let Some(place) = self.soft.quiet(self.rhythm.quiet(), STILL, Instant::now()) else {
			return Ok(());
		};
		let part = self.sent.part(&place);
		let (width, height) = (part.width as u32, part.height as u32);
		let picture = Picture {
			width,
			height,
			pixels: part.bytes,
		};
		let bytes = png(&picture, width, height)?;
		self.sent_stills += 1;
		let mut body = self.header(self.sent_stills, PNG, true, &[place]);
		body.extend_from_slice(&bytes);
		self.line.sends_still(self.sent_stills, body.len(), Instant::now());
		BUDGET.lock().unwrap().sends(body.len(), Instant::now());
		self.output.send(kind::STILL, self.id, body);
		Ok(())
	}

	/// Tells where the pointer is and what it looks like, when that is news.
	fn point(&mut self) {
		if self.captured == 0 || self.pointed.elapsed() < POINTER {
			return;
		}
		self.pointed = Instant::now();
		let now = self.place.as_ref().and_then(pointer::look);
		if now.is_some() && now != self.pointer {
			self.pointer = now;
			let (at, shape) = now.unwrap_or_default();
			self.say(json!({ "pointer": at, "shape": shape }));
		}
	}

	/// A picture's header: its number, when it was captured, the whole picture's size, its format, where it is new.
	fn header(&self, number: u32, format: u8, key: bool, new: &[Rect]) -> Vec<u8> {
		let mut head = Vec::with_capacity(20 + new.len() * 8);
		head.extend(number.to_le_bytes());
		head.extend(self.captured.to_le_bytes());
		head.extend((self.sent.width as u16).to_le_bytes());
		head.extend((self.sent.height as u16).to_le_bytes());
		head.extend([format, u8::from(key)]);
		head.extend((new.len() as u16).to_le_bytes());
		for area in new {
			for side in [area.left, area.top, area.width(), area.height()] {
				head.extend((side as u16).to_le_bytes());
			}
		}
		head
	}

	/// Takes a viewer's word, heard at `heard`: what it drew, what it wants, how large it shows the picture.
	fn take(&mut self, said: Feedback, heard: Instant) -> Result<(), Failure> {
		if self.line.drew(said.video, said.still, heard) {
			self.encoder.set_rate(self.line.rate());
		}
		if said.wants_key {
			self.wants_key = true;
			// Whatever was on its way is lost to this viewer.
			self.line.forget();
		}
		if said.wants_sharp {
			self.soft.add(&[self.sent.whole()], Instant::now());
		}
		self.viewer = said.size;
		self.resize()
	}

	/// Takes the size that fits the viewer now, with a new encoder and a key frame.
	fn resize(&mut self) -> Result<(), Failure> {
		let full = (self.screen.picture.width, self.screen.picture.height);
		let size = fitting(full, self.viewer);
		if size == (self.sent.width, self.sent.height) {
			return Ok(());
		}
		self.encoder = Encoder::start(
			self.codec,
			(size.0 as u32, size.1 as u32),
			self.line.rate(),
			self.encoding,
		)
		.map_err(start_failure)?;
		self.scaler = Scaler::new(full, size);
		self.sent = Pixels::new(size.0, size.1);
		self.frame = vec![0; size.0 * size.1 * 3 / 2];
		let whole = self.sent.whole();
		self.scaler.scale(&self.screen.picture, &mut self.sent, &whole);
		to_nv12(&self.sent, &whole, &mut self.frame);
		self.changed.clear();
		self.soft.clear();
		self.wants_key = true;
		Ok(())
	}
}

/// How fast pictures follow each other: on a slow computer something that moves stands still between two of them for longer
/// than a place has to be quiet, and would be sent sharp again and again.
#[derive(Default)]
struct Rhythm {
	last: Option<Instant>,
	between: Duration,
}

impl Rhythm {
	/// A picture came at `now`.
	fn beats(&mut self, now: Instant) {
		let gap = self
			.last
			.map_or(Duration::MAX, |last| now.saturating_duration_since(last));
		self.last = Some(now);
		// After a pause it is another movement.
		self.between = if gap < Duration::from_secs(1) {
			(self.between + gap) / 2
		} else {
			Duration::ZERO
		};
	}

	/// How long a place is quiet before it is sent sharp.
	fn quiet(&self) -> Duration {
		// What blinks or moves more slowly still is sent sharp between two steps: nobody waits longer for the rest.
		(self.between * 3).clamp(QUIET, LONGEST_QUIET)
	}
}

/// The size to send for a viewer of `viewer` pixels: as many eighths of the full size as cover it.
fn fitting((width, height): (usize, usize), viewer: (u32, u32)) -> (usize, usize) {
	let part = |shown: u32, full: usize| f64::from(shown) / full as f64;
	let fits = if viewer.0 == 0 || viewer.1 == 0 {
		1.0
	} else {
		part(viewer.0, width).min(part(viewer.1, height))
	};
	let eighths = ((fits * 8.0).ceil() as usize).clamp(2, 8);
	// Video wants even sizes.
	((width * eighths / 8) & !1, (height * eighths / 8) & !1)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_viewer_gets_eighths_of_the_screen_that_cover_it() {
		assert_eq!(fitting((1920, 1080), (0, 0)), (1920, 1080));
		assert_eq!(fitting((1920, 1080), (960, 540)), (960, 540));
		assert_eq!(fitting((1920, 1080), (961, 541)), (1200, 674));
		assert_eq!(fitting((1920, 1080), (10, 10)), (480, 270));
		assert_eq!(fitting((1280, 800), (4000, 4000)), (1280, 800));
	}

	#[test]
	fn what_moves_slowly_is_not_taken_for_quiet() {
		let (start, mut rhythm) = (Instant::now(), Rhythm::default());
		(0..60).for_each(|at| rhythm.beats(start + Duration::from_millis(at * 16)));
		assert_eq!(rhythm.quiet(), QUIET);
		(0..20).for_each(|at| rhythm.beats(start + Duration::from_millis(1000 + at * 300)));
		assert_eq!(rhythm.quiet(), LONGEST_QUIET);
		assert!(rhythm.quiet() > Duration::from_millis(300));
		rhythm.beats(start + Duration::from_secs(20));
		assert_eq!(rhythm.quiet(), QUIET);
	}

	#[test]
	fn feedback_is_read_whole_or_not_at_all() {
		let mut body = vec![5, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0x80, 2, 0xe0, 1];
		assert!(Feedback::read(&body).is_none());
		body.extend([16, 39, 0, 0]);
		let said = Feedback::read(&body).unwrap();
		assert_eq!(
			(said.video, said.still, said.wants_key, said.wants_sharp),
			(5, 2, true, true)
		);
		assert_eq!(said.size, (640, 480));
	}
}
