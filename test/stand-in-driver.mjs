#!/usr/bin/env node

// A driver for tests, on any system: it speaks the real protocol (`docs/protocol.md`) and operates nothing. What it lacks
// comes from files beside it: `missing` names a permission not granted. Lines a test adds to `STAND_IN_NEWS` go out as
// events of the view it shows, `half` a picture's first piece and `rest` what is left of it; a view asked while `STAND_IN_SLOW` is there is never answered, one asked while `STAND_IN_MUTE` is gets no picture, one while `STAND_IN_LOCKS` is finds the screen just locked.

import { randomFillSync } from "node:crypto";
import { appendFileSync, existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { crc32, deflateSync } from "node:zlib";

const KEPT = process.env.STAND_IN_MISSING ?? join(process.env.HOME ?? "/tmp", "stand-in-missing");

/** Whether the test keeps `what` away from this driver. */
function isMissing(what) {
	return existsSync(KEPT) && readFileSync(KEPT, "utf8").trim() === what;
}

function status() {
	const permission = (id, name) => ({ id, name, granted: !isMissing(id) });
	return {
		system: "macos",
		osVersion: "26.4.0",
		locked: false,
		permissions: [permission("accessibility", "Accessibility"), permission("screenRecording", "Screen Recording")],
		holder: { name: "pi-env", path: join(dirname("/opt/pi-env"), "pi-env") },
	};
}

function send(kind, id, body) {
	const PIECE = 65536;
	for (let at = 0; at === 0 || at < body.length; at += PIECE) {
		const part = body.subarray(at, at + PIECE);
		const head = Buffer.alloc(9);
		head.writeUInt32LE(part.length + 5, 0);
		head[4] = at + PIECE < body.length ? kind | 0x80 : kind;
		head.writeUInt32LE(id, 5);
		process.stdout.write(Buffer.concat([head, part]));
	}
}
const json = (value) => Buffer.from(JSON.stringify(value));

/** A PNG of noise, 300 by 240: about 200 KB, so it goes in pieces. */
function png() {
	const chunk = (type, data) => {
		const body = Buffer.concat([Buffer.from(type), data]);
		const ends = Buffer.alloc(8);
		ends.writeUInt32BE(data.length, 0);
		ends.writeUInt32BE(crc32(body), 4);
		return Buffer.concat([ends.subarray(0, 4), body, ends.subarray(4)]);
	};
	const rows = randomFillSync(Buffer.alloc(240 * 901));
	for (let row = 0; row < 240; row++) rows[row * 901] = 0;
	const head = Buffer.from([0, 0, 1, 44, 0, 0, 0, 240, 8, 2, 0, 0, 0]);
	const start = Buffer.from([0x89, 0x50, 0x4e, 0x47, 13, 10, 26, 10]);
	return Buffer.concat([start, chunk("IHDR", head), chunk("IDAT", deflateSync(rows)), chunk("IEND", Buffer.alloc(0))]);
}

const seen = status();
const picture = png();
const shot = { mimeType: "image/png", width: 300, height: 240, pixelsPerPoint: 1 };
const surroundings = { front: "Notes", keyboard: "Notes", pointer: [1, 2], windowOrder: [7] };

/** A view recorded from the macOS driver (`screen.fixture`): its video and stills, in the order they came. */
function recorded() {
	const bytes = readFileSync(process.env.STAND_IN_FIXTURE);
	const messages = [];
	for (let at = 0; at < bytes.length; ) {
		const length = bytes.readUInt32LE(at);
		messages.push({ kind: bytes[at + 4], body: bytes.subarray(at + 5, at + 5 + length) });
		at += 5 + length;
	}
	return messages;
}

/** Notes for the test what a viewer did: a line per message. */
function note(line) {
	if (process.env.STAND_IN_LOG !== undefined) appendFileSync(process.env.STAND_IN_LOG, `${line}\n`);
}

const DISPLAY = { display: 1, name: "Built-in Display", width: 640, height: 360, main: true };

/** The recording's first picture, made long enough for two pieces: what follows a key frame's data is ignored. */
function pieces() {
	const { body } = recorded().find(({ kind }) => kind === 7);
	const long = Buffer.concat([body, Buffer.alloc(70_000)]);
	const head = (length, kind) => {
		const bytes = Buffer.alloc(9);
		bytes.writeUInt32LE(length + 5, 0);
		bytes[4] = kind;
		bytes.writeUInt32LE(shown, 5);
		return bytes;
	};
	const [first, second] = [long.subarray(0, 65536), long.subarray(65536)];
	return Buffer.concat([head(first.length, 0x87), first, head(second.length, 7), second]);
}

/** The view shown last: the one the news is of. */
let shown = 0;
const { STAND_IN_NEWS: news } = process.env;
if (news !== undefined) {
	const read = () => (existsSync(news) ? readFileSync(news, "utf8") : "");
	let said = read().length;
	// Read again and again: a watch would miss what comes before it has looked for the first time.
	const look = () => {
		const text = read();
		for (const line of text.slice(said).split("\n").filter(Boolean)) {
			// A key frame's pieces, with whatever the test puts between them.
			if (line === "half" || line === "rest") {
				process.stdout.write(line === "half" ? pieces().subarray(0, 65545) : pieces().subarray(65545));
				continue;
			}
			send(6, shown, Buffer.from(line));
		}
		said = text.length;
	};
	setInterval(look, 10).unref();
}

/** How large the page shows the picture. */
let shownSize = "";

function view(id, { codecs, width, height, encoding }) {
	shown = id;
	note(`view ${codecs.join(",")} ${width > 0 && height > 0} ${encoding ?? "auto"}`);
	const displays = [DISPLAY];
	if (process.env.STAND_IN_DISPLAYS === "2") displays.push({ ...DISPLAY, display: 2, name: "Studio", main: false });
	send(3, id, json({ codec: "h264", width: 640, height: 360, displays }));
	if (process.env.STAND_IN_MUTE !== undefined && existsSync(process.env.STAND_IN_MUTE)) return;
	for (const { kind, body } of recorded()) send(kind, id, body);
}

/** How many inputs of each view are done. */
const did = new Map();

/** Notes an input, and says that it is done: while `STAND_IN_TYPES` is there only once that is gone. */
function take(id, body) {
	note(`input ${body.toString("hex")}`);
	if (body[0] === 1) return;
	did.set(id, (did.get(id) ?? 0) + 1);
	const isDone = () => {
		if (process.env.STAND_IN_TYPES !== undefined && existsSync(process.env.STAND_IN_TYPES)) setTimeout(isDone, 5);
		else send(6, id, json({ did: did.get(id), ...(isMissing("input") && { late: true, refused: true }) }));
	};
	isDone();
}

function answer(id, request) {
	if (request.do === "view") {
		if (seen.permissions.some(({ granted }) => !granted))
			return send(4, id, json({ code: "not_permitted", message: "macOS does not allow this yet." }));
		if (process.env.STAND_IN_LOCKS !== undefined && existsSync(process.env.STAND_IN_LOCKS)) {
			send(6, id, json({ locked: true }));
			return send(4, id, json({ code: "locked", message: "The screen is locked." }));
		}
		if (process.env.STAND_IN_SLOW !== undefined && existsSync(process.env.STAND_IN_SLOW)) return note("slow view");
		return view(id, request);
	}
	if (request.do === "unview") {
		note("unview");
		return send(3, id, json({}));
	}
	if (request.do === "cancel") {
		note(`cancel ${request.request}`);
		return send(3, id, json({}));
	}
	if (request.do === "control") {
		note(`control ${request.on ? "on" : "off"}`);
		// As on Windows, where no permission is missing.
		if (request.on && isMissing("administrator")) {
			const message = "A program run as administrator is in front.";
			return send(4, id, json({ code: "unsupported", message }));
		}
		if (request.on && status().permissions.some(({ id, granted }) => id === "accessibility" && !granted)) {
			const message = "macOS does not allow this yet.";
			return send(4, id, json({ code: "not_permitted", message, permission: "Accessibility" }));
		}
		const give = () => {
			if (process.env.STAND_IN_GRANTS !== undefined && existsSync(process.env.STAND_IN_GRANTS))
				return setTimeout(give, 5);
			if (request.on) send(6, request.stream, json({ used: false }));
			return send(3, id, json({ controls: request.on }));
		};
		return give();
	}
	switch (request.do) {
		case "ping":
			return send(3, id, json({}));
		case "status":
			return send(3, id, json(seen));
		case "permissions":
			return send(3, id, json(status()));
		case "apps":
			return send(
				3,
				id,
				json({
					apps: [
						{ app: "Notes", bundle: "a.b", pid: 1, inFront: true, windows: [] },
						{ app: "Admin", bundle: "admin.exe", pid: 2, inFront: false, windows: [], administrator: true },
					],
				}),
			);
		case "screenshot":
			send(5, id, picture);
			return send(3, id, json(shot));
		case "press": {
			if (request.label === "Same")
				return send(4, id, json({ code: "ambiguous", message: "2 elements match", candidates: [{ ref: "e1" }] }));
			if (request.label === "Crash") process.exit(3);
			if (request.label === "Never") return note(`never ${id}`);
			note(`press ${request.label}`);
			const did = {
				did: `pressed ${request.label} in ${request.app}`,
				surroundings: { before: surroundings, after: surroundings },
			};
			if (request.see !== "screenshot") return send(3, id, json(did));
			send(5, id, picture);
			return send(3, id, json({ ...did, screenshot: shot }));
		}
		default:
			return send(4, id, json({ code: "bad_request", message: `unknown request ${request.do}` }));
	}
}

if (process.argv.includes("permissions")) {
	console.log(JSON.stringify(status()));
	process.exit(0);
}
// Its start takes as long as `STAND_IN_HELD` is there.
if (process.env.STAND_IN_HELD !== undefined) note("starting");
while (process.env.STAND_IN_HELD !== undefined && existsSync(process.env.STAND_IN_HELD)) {
	await new Promise((resolve) => setTimeout(resolve, 5));
}
send(
	1,
	0,
	json({
		protocol: Number(process.env.STAND_IN_PROTOCOL ?? 2),
		version: "driver-v1",
		system: "macos",
		pid: process.pid,
	}),
);
let rest = Buffer.alloc(0);
process.stdin.on("data", (chunk) => {
	rest = Buffer.concat([rest, chunk]);
	while (rest.length >= 4 && rest.length >= rest.readUInt32LE(0) + 4) {
		const length = rest.readUInt32LE(0);
		if (rest[4] === 9) take(rest.readUInt32LE(5), rest.subarray(9, length + 4));
		if (rest[4] === 10) {
			note(`drawn ${rest.readUInt32LE(9)} ${rest.readUInt32LE(13)}`);
			const size = `size ${rest.readUInt16LE(19)} ${rest.readUInt16LE(21)}`;
			if (size !== shownSize) note(size);
			shownSize = size;
		}
		if (rest[4] === 2) answer(rest.readUInt32LE(5), JSON.parse(rest.subarray(9, length + 4)));
		rest = rest.subarray(length + 4);
	}
});
process.stdin.on("end", () => process.exit(0));
