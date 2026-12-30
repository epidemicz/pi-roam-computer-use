// A screen while it is open on the page: its link, the player on its canvas, and whether the person controls it. It asks
// for pictures only while the page is seen, and starts watching: control is asked for, and gone after a lost connection, a
// locked screen or a glance away. What may no longer be seen is taken off the canvas at once. Once someone at the computer
// stopped the pictures, none is asked for until the person here says so.

import type { MessageData } from "@earendil-works/pi-roam/v1";
import { type Display, encodePoint, type Point } from "./own.ts";
import type { Person } from "./people.ts";
import { KIND } from "./protocol.ts";
import { along, encodeHeld, letGo, type Spot, typeText } from "./screen-input.ts";
import { type Attach, type LinkState, Refused, type Run, ScreenLink } from "./screen-link.ts";
import { type Codec, decodableCodecs, ScreenPlayer } from "./screen-player.ts";
import type { Why } from "./turns.ts";

/** A size in the device's pixels. */
export type Size = { readonly width: number; readonly height: number };

/** How the computer chooses a video encoder. */
export type EncodingMode = "auto" | "hardware" | "software";

/** How a screen stands, for the person. */
export type ScreenState = {
	readonly link: LinkState;
	readonly controls: boolean;
	/** They did something in the picture, and the control for it is on its way (`use`). */
	readonly taking: boolean;
	/** Where the text cursor is there, while the person controls it and the app there says so. */
	readonly caret?: Spot;
	/** The picture's size, once there is one. */
	readonly size?: Size;
	readonly displays: readonly Display[];
	/** The display shown, once another than the main one was picked. */
	readonly display?: number;
	readonly locked: boolean;
	/** The computer's system, once it said so: its keyboard has other modifiers than a Mac's. */
	readonly system?: string;
	/** How often in a row the pictures were asked for again because none came, and what was in the way the last time. */
	readonly tries: number;
	readonly trouble?: Problem;
	/** Why there is no picture: the browser can't, or the computer said so (`code` as the driver's). */
	readonly problem?: Problem;
	/** Why the person can't control it though they may: the computer said so. */
	readonly controlProblem?: Problem;
	/** Who else has this computer's screen open. */
	readonly people: readonly Person[];
	/** The left button is down there, of what this page did. */
	readonly holds?: boolean;
	/** Something the person just did was left out: why, and for whom where someone else was in the way. */
	readonly dropped?: { readonly why: Why | "long" | "slow"; readonly by: string };
};

/** How the pictures come (`measured`). */
export type Measured = {
	readonly pictures: number;
	readonly bytes: number;
	/** How long the computer takes to answer, all the way there and back. */
	readonly answerMs: number;
	/** From when a picture was on the computer's screen until it was drawn here: half of them sooner, and the latest. */
	readonly delay: { readonly half: number; readonly worst: number } | undefined;
	readonly size: Size | undefined;
};

/** What stands in the way, `code` as the driver's. */
export type Problem = { readonly code: string; readonly message: string; readonly said?: MessageData };

/** What a refusal says stands in the way. */
const problemOf = ({ code, message, said }: Refused): Problem => ({ code, message, ...(said && { said }) });

/** A screen just opened. */
export const OPENING: ScreenState = {
	link: "connecting",
	controls: false,
	taking: false,
	displays: [],
	locked: false,
	people: [],
	tries: 0,
};

/** How long a hidden page keeps its pictures: a glance at another tab starts nothing over. */
const HIDDEN_MS = 3000;

/**
 * How long the first picture may take before it is asked for again, and how much longer after each time, up to the most:
 * a computer's capture sometimes never starts, and the driver's own attempts take 8 s; over a slow line it comes late.
 */
const PATIENCE_MS = { first: 10_000, more: 5000, most: 30_000 };

/** How soon pictures that ended or were refused are asked for again: soon, then ever later, up to the last. */
const AGAIN_MS = [500, 2000, 5000, 10_000];

/** What asking again does not change: a person has to do something first. */
const FINAL = new Set(["not_permitted", "locked", "bad_request", "no_codecs", "stopped_there"]);

/** How long what a person did waits for the control it asked for: later the picture may be another. */
const TAKING_MS = 1000;

/** How long it stands that something was left out. */
const DROPPED_MS = 2500;

/** How often a page says where its person points, at most; and what they hold, while they do. */
const POINT_MS = 50;
const HOLDING_MS = 1000;

/** A picture and the view it is of. */
type Coming = { readonly view: number; readonly kind: "video" | "still"; readonly body: Uint8Array<ArrayBuffer> };

/**
 * The view of the screen on this page. The server numbers each, and the number is on every picture, on what was drawn and
 * on all input: what is of another view is dropped, on both sides. A display changed, a screen unlocked or a tab seen again
 * is a new view. While one is asked for, what comes waits for the answer that says its number.
 */
type View =
	| { readonly kind: "none" }
	| { readonly kind: "asked"; readonly early: Coming[] }
	| { readonly kind: "shown"; readonly number: number; readonly player: ScreenPlayer };

const NO_VIEW: View = { kind: "none" };

/** What was done in view `view` since `since`, while its control is asked for. */
type Taking = { readonly view: number; readonly since: number; readonly records: Uint8Array[] };

/** One open screen, from `start` until `stop`. */
export class ScreenSession {
	readonly #canvas: HTMLCanvasElement;
	/** How large the picture shows now. */
	readonly #shown: () => Size;
	readonly #onChange: (state: ScreenState) => void;
	readonly #link: ScreenLink;
	#state = OPENING;
	#view = NO_VIEW;
	#encoding: EncodingMode;
	#hidden: ReturnType<typeof setTimeout> | undefined;
	#isFront = true;
	readonly #onAway: () => void;
	readonly #onPointer: (at: Spot, shape: string) => void;
	#again: ReturnType<typeof setTimeout> | undefined;
	/** Someone at the computer stopped the pictures: only the person here asks for them again. */
	#stoppedThere = false;
	/** Rises with each view asked: only the newest gets a player. */
	#turn = 0;
	/** Where the others point, by their id, and who draws it. */
	#points: ReadonlyMap<number, Point> = new Map();
	readonly #pointers = new Set<() => void>();
	/** Where the person points: said last, and to be said. */
	#pointing: { readonly at: Spot | undefined } | undefined;
	#pointTimer: ReturnType<typeof setTimeout> | undefined;
	#dropped: ReturnType<typeof setTimeout> | undefined;
	/** What the person did in view `view` since they asked for its control by doing it. */
	#taking: Taking | undefined;
	/** The buttons and keys the person holds, and the timer that says so again and again. */
	readonly #held = { buttons: new Set<number>(), keys: new Set<number>() };
	#holding: ReturnType<typeof setInterval> | undefined;
	/** Of the time since `measured`: the pictures drawn, when each was captured and drawn, and all that came. */
	#counted: { drawn: { readonly captured: number; readonly at: number }[]; bytes: number } = { drawn: [], bytes: 0 };
	/** Rises with each asking for control and each loss of it, likewise. */
	#controlTurn = 0;

	constructor(
		canvas: HTMLCanvasElement,
		link: { readonly attach: Attach; readonly runOf: () => Run },
		shown: () => Size,
		onChange: (state: ScreenState) => void,
		/** Before its picture goes because nobody looks at it: the last moment to keep one. */
		onAway: () => void = () => {},
		display?: number,
		/** The computer's own pointer is there now, and looks like that. */
		onPointer: (at: Spot, shape: string) => void = () => {},
		/** The encoding mode chosen on this device. */
		encoding: () => EncodingMode = () => "auto",
	) {
		this.#encoding = encoding();
		this.#onPointer = onPointer;
		this.#onAway = onAway;
		if (display !== undefined) this.#state = { ...this.#state, display };
		this.#canvas = canvas;
		this.#shown = shown;
		this.#onChange = onChange;
		this.#link = new ScreenLink(link.attach, link.runOf, {
			onState: (link) => {
				this.#change({ link, controls: false, locked: false });
				if (link === "open") this.#seen();
				else {
					this.#change({ people: [] });
					this.#blank();
				}
			},
			onVideo: (view, body) => this.#take({ view, kind: "video", body }),
			onStill: (view, body) => this.#take({ view, kind: "still", body }),
			onPoint: (person, at) => this.#pointed(person, at),
			onEvent: (view, { stopped, byPerson, locked, controls, people, dropped, caret, pointer, shape }) => {
				if (people !== undefined) this.#change({ people });
				if (dropped !== undefined) this.#droppedFor(dropped);
				if (this.#view.kind === "shown" && view !== 0 && view !== this.#view.number) return;
				// Taken away, or given for another view by the server.
				if (controls !== undefined || locked === true) this.#change({ controls: controls === true });
				if (locked !== undefined) this.#lock(locked);
				if (pointer !== undefined) {
					this.#onPointer({ x: pointer[0] / 65_535, y: pointer[1] / 65_535 }, shape ?? "arrow");
				}
				if (caret !== undefined) this.#change({ caret: { x: caret[0] / 65_535, y: caret[1] / 65_535 } });
				if (stopped !== undefined) this.#stopped(stopped, byPerson === true);
			},
		});
	}

	/** What came and was drawn since the last time this was asked, and how long that took. */
	async measured(): Promise<Measured> {
		const { drawn, bytes } = this.#counted;
		this.#counted = { drawn: [], bytes: 0 };
		const asked = performance.now();
		const { at } = await this.#link.ask({ do: "ping", clock: true });
		const answerMs = performance.now() - asked;
		// Its clock said that halfway.
		const ahead = typeof at === "number" ? at / 1000 - (asked + answerMs / 2) : undefined;
		const delays = drawn.map(({ captured, at }) => at + (ahead ?? 0) - captured / 1000).sort((a, b) => a - b);
		const half = delays[Math.floor(delays.length / 2)];
		const delay = ahead === undefined || half === undefined ? undefined : { half, worst: delays.at(-1)! };
		return { pictures: drawn.length, bytes, answerMs, delay, size: this.#state.size };
	}

	start(): void {
		document.addEventListener("visibilitychange", this.#seen);
		this.#link.start();
	}

	stop(): void {
		document.removeEventListener("visibilitychange", this.#seen);
		clearTimeout(this.#hidden);
		clearTimeout(this.#again);
		clearTimeout(this.#pointTimer);
		clearTimeout(this.#dropped);
		clearInterval(this.#holding);
		this.#end();
		this.#link.stop();
	}

	/** Shows display `display` from now on, its main one where none is given: at once, or when the person looks at it. */
	async show(display: number | undefined): Promise<void> {
		const { display: _before, ...state } = this.#state;
		this.#state = display === undefined ? state : { ...state, display };
		if (this.#isFront) await this.view();
		else this.#blank();
	}

	/** Chooses the encoder and starts another view when one is already being asked for or shown. */
	setEncoding(encoding: EncodingMode): void {
		if (encoding === this.#encoding) return;
		this.#encoding = encoding;
		if (this.#view.kind !== "none") void this.view();
	}

	/** The person asks for the pictures, of display `display` from now on where one is given. */
	async view(display = this.#state.display): Promise<void> {
		// Nothing of the last view stays: neither its picture, which another display's is easily taken for, nor its lock.
		this.#blank();
		// Who controlled the last view is given the control of this one, and watches until then.
		this.#change({ locked: false, controls: false });
		this.#stoppedThere = false;
		if (document.hidden || !this.#isFront) return;
		const turn = this.#turn;
		const { problem: _solved, ...state } = this.#state;
		this.#state = state;
		this.#change(display === undefined ? {} : { display });
		this.#view = { kind: "asked", early: [] };
		this.#askAgain(Math.min(PATIENCE_MS.first + PATIENCE_MS.more * this.#state.tries, PATIENCE_MS.most));
		const codecs = await decodableCodecs();
		// Asked for another one meanwhile: this one, asked last, would take its place on the server.
		if (turn !== this.#turn) return;
		if (codecs.size === 0) return this.#change({ problem: { code: "no_codecs", message: "" } });
		try {
			const which = display === undefined ? {} : { display };
			const answer = await this.#link.ask({
				do: "view",
				codecs: [...codecs.keys()],
				encoding: this.#encoding,
				...this.#shown(),
				...which,
			});
			if (turn !== this.#turn) return;
			// Locked while it was asked for: it is over, and says when the screen is unlocked.
			if (this.#state.locked) return this.#end();
			this.#play(Number(answer.view), codecs.get(answer.codec as Codec)!);
			const system = answer.system === undefined ? {} : { system: String(answer.system) };
			this.#change({ displays: answer.displays as Display[], ...system });
		} catch (error) {
			// A lost connection says so itself.
			if (turn !== this.#turn || !(error instanceof Refused)) return;
			// Of a view that never was nobody hears an unlock either: the person asks again.
			this.#trouble(problemOf(error));
		}
	}

	/** Asks to control the screen, or gives it back: that counts at once. */
	async control(on: boolean): Promise<void> {
		const { controlProblem: _solved, ...state } = this.#state;
		this.#state = state;
		this.#change(on ? {} : { controls: false });
		const turn = ++this.#controlTurn;
		try {
			const { controls } = await this.#link.ask({ do: "control", on });
			if (turn === this.#controlTurn) this.#change({ controls: controls === true });
		} catch (error) {
			if (turn !== this.#controlTurn) return;
			const said = error instanceof Refused ? { controlProblem: problemOf(error) } : {};
			this.#change({ controls: false, ...said });
		}
	}

	/**
	 * The person does something in the picture: they control the screen from here on. What they do until the computer gave
	 * that waits a moment for it.
	 */
	use(): void {
		if (this.#state.controls || this.#taking !== undefined) return;
		if (this.#state.size === undefined || this.#view.kind !== "shown") return;
		const taking: Taking = { view: this.#view.number, since: performance.now(), records: [] };
		this.#taking = taking;
		void this.control(true).then(() => {
			if (this.#taking === taking) this.#took(taking);
		});
		this.#change({ taking: true });
	}

	#took({ view, since, records }: Taking): void {
		this.#taking = undefined;
		this.#change({ taking: false });
		if (!this.#state.controls || records.length === 0) return;
		const stands = this.#view.kind === "shown" && this.#view.number === view;
		if (stands && performance.now() - since < TAKING_MS) for (const record of records) this.input(record);
		else this.#droppedFor({ why: "slow", by: "" });
	}

	/** Sends what the person did, while they control the screen and see it: before its first picture they aim at nothing. */
	input(record: Uint8Array): void {
		if (this.#taking !== undefined) {
			this.#taking.records.push(record);
			return;
		}
		if (!this.#state.controls || this.#state.size === undefined || this.#view.kind !== "shown") return;
		this.#link.send(KIND.input, record, this.#view.number);
		this.#hold(record);
	}

	/** Types `text`, all of it or nothing. */
	type(text: string): void {
		const record = typeText(text);
		if (record === "too long") this.#droppedFor({ why: "long", by: "" });
		else if (record !== undefined) this.input(record);
	}

	/** Notes what `record` presses or lets go. While anything is held the server hears it again and again: else it comes up. */
	#hold(record: Uint8Array): void {
		const [type, second, third, fourth] = record;
		if (type === 7) for (const held of Object.values(this.#held)) held.clear();
		if (type === 2) this.#held.buttons[third === 0 ? "delete" : "add"](second!);
		if (type === 4) this.#held.keys[second === 0 ? "delete" : "add"](third! | (fourth! << 8));
		const holds = this.#held.buttons.has(0);
		if (holds !== (this.#state.holds ?? false)) {
			this.#state = { ...this.#state, holds };
			this.#onChange(this.#state);
		}
		clearInterval(this.#holding);
		if (this.#held.buttons.size + this.#held.keys.size === 0) return;
		this.#holding = setInterval(() => {
			if (this.#view.kind === "shown") this.#link.send(KIND.holding, encodeHeld(this.#held), this.#view.number);
		}, HOLDING_MS);
	}

	/** Tells the others where the person points; nowhere: `undefined`. */
	point(at: Spot | undefined): void {
		const waits = this.#pointTimer !== undefined;
		this.#pointing = { at };
		if (waits) return;
		this.#sayPoint();
	}

	#sayPoint(): void {
		const { at } = this.#pointing!;
		this.#pointing = undefined;
		if (this.#view.kind === "shown") {
			this.#link.send(KIND.point, encodePoint(at && { x: along(at.x), y: along(at.y) }), this.#view.number);
		}
		this.#pointTimer = setTimeout(() => {
			this.#pointTimer = undefined;
			if (this.#pointing !== undefined) this.#sayPoint();
		}, POINT_MS);
	}

	/** Where the others point now, by their id: a new map at each change (`onPoints`). */
	readonly points = (): ReadonlyMap<number, Point> => this.#points;

	/** Calls `changed` whenever `points` is another; answers how to end it. */
	readonly onPoints = (changed: () => void): (() => void) => {
		this.#pointers.add(changed);
		return () => this.#pointers.delete(changed);
	};

	#pointed(person: number, at: Point | undefined): void {
		const points = new Map(this.#points);
		if (at === undefined) points.delete(person);
		else points.set(person, at);
		this.#points = points;
		for (const changed of this.#pointers) changed();
	}

	#droppedFor(dropped: NonNullable<ScreenState["dropped"]>): void {
		// What was held came up there.
		if (dropped.why === "expired" || dropped.why === "computer") this.#hold(letGo());
		clearTimeout(this.#dropped);
		this.#change({ dropped });
		this.#dropped = setTimeout(() => {
			const { dropped: _over, ...state } = this.#state;
			this.#state = state;
			this.#change({});
		}, DROPPED_MS);
	}

	/** The picture shows larger or smaller now. */
	resized(): void {
		const { width, height } = this.#shown();
		if (this.#view.kind === "shown") this.#view.player.show(width, height);
	}

	/** The pictures ended: asked for again by itself, but not when someone at the computer ended them. */
	#stopped(why: string, byPerson: boolean): void {
		this.#blank();
		this.#change({ controls: false });
		if (byPerson) {
			this.#stoppedThere = true;
			this.#change({ problem: { code: "stopped_there", message: why } });
			return;
		}
		this.#trouble({ code: "stopped", message: why });
	}

	/** The computer's screen was locked: its view is over. Unlocked, another one is asked for. */
	#lock(locked: boolean): void {
		const isAsked = this.#view.kind === "asked";
		// The answer to one asked for is still to come.
		if (locked && !isAsked) this.#blank();
		this.#change({ locked });
		if (locked) return;
		if (isAsked) void this.view();
		else this.#seen();
	}

	/** Whether the person has this screen before them: one behind another tab stops as on a hidden page. */
	setFront(isFront: boolean): void {
		if (this.#isFront === isFront) return;
		this.#isFront = isFront;
		if (!isFront && (this.#state.controls || this.#state.taking)) void this.control(false);
		this.#seen();
	}

	/** The page is seen, or the link is there: the pictures are asked for where that is still to do. */
	readonly #seen = (): void => {
		clearTimeout(this.#hidden);
		if (!document.hidden && this.#isFront) {
			const { link, locked } = this.#state;
			const wanted = this.#view.kind === "none" && !this.#stoppedThere && !locked;
			if (wanted && link === "open") void this.view();
			return;
		}
		this.#hidden = setTimeout(() => {
			this.#onAway();
			this.#blank();
			// Nobody tells a page without a view when the screen is unlocked: it asks once it is seen again.
			this.#change({ controls: false, locked: false });
			void this.#link.ask({ do: "unview" }).catch(() => {});
		}, HIDDEN_MS);
	};

	/** Shows view `number`, and what came of it before its answer. */
	#play(number: number, config: VideoDecoderConfig): void {
		const early = this.#view.kind === "asked" ? this.#view.early : [];
		const player = new ScreenPlayer(
			this.#canvas,
			config,
			(feedback) => this.#link.send(KIND.feedback, feedback, number),
			(size) => {
				clearTimeout(this.#again);
				const { trouble: _over, ...state } = this.#state;
				this.#state = state;
				this.#change({ size, tries: 0 });
			},
			(captured) => {
				// Nobody asks: as many as fit a second.
				if (this.#counted.drawn.length < 120) this.#counted.drawn.push({ captured, at: performance.now() });
			},
		);
		this.#view = { kind: "shown", number, player };
		this.#link.shows(number);
		this.resized();
		for (const picture of early) this.#take(picture);
	}

	#take(picture: Coming): void {
		this.#counted.bytes += picture.body.length;
		if (this.#view.kind === "asked") this.#view.early.push(picture);
		else if (this.#view.kind === "shown" && picture.view === this.#view.number) {
			void this.#view.player[picture.kind](picture.body);
		}
	}

	/** Ends the pictures and takes the last one off the page, and the others' pointers with it: they were in that one. */
	#blank(): void {
		this.#end();
		this.#points = new Map();
		this.#canvas.width = 0;
		const { size: _gone, caret: _went, ...state } = this.#state;
		this.#state = state;
		this.#change({});
	}

	/** Asks for the pictures again after `ms`, unless one came or something else is up by then. */
	#askAgain(ms: number): void {
		clearTimeout(this.#again);
		this.#again = setTimeout(() => {
			const { size, locked, link, tries } = this.#state;
			if (size !== undefined || locked || link !== "open" || !this.#isFront || document.hidden) return;
			this.#change({ tries: tries + 1 });
			void this.view();
		}, ms);
	}

	/** There are no pictures, because of `problem`: it stands where only a person can change it, else it is tried again. */
	#trouble(problem: Problem): void {
		const isFinal = FINAL.has(problem.code);
		this.#change({ locked: false, [isFinal ? "problem" : "trouble"]: problem });
		if (isFinal) return;
		this.#askAgain(AGAIN_MS[Math.min(this.#state.tries, AGAIN_MS.length - 1)]!);
	}

	#end(): void {
		this.#turn++;
		clearTimeout(this.#again);
		if (this.#view.kind === "shown") this.#view.player.close();
		this.#view = NO_VIEW;
	}

	#change(part: Partial<ScreenState>): void {
		if (part.controls === false) {
			this.#taking = undefined;
			if (part.taking === undefined) part = { ...part, taking: false };
			this.#controlTurn++;
			this.#hold(letGo());
		}
		this.#state = { ...this.#state, ...part };
		this.#onChange(this.#state);
	}
}
