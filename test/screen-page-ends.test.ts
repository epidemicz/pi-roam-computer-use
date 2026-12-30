// A computer's screen in the app, in a real browser (`test/screen-page.ts`). When its picture and its control
// end: the tab closed or unseen, the screen locked, stopped at the computer.

import assert from "node:assert/strict";
import { appendFile, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { it } from "node:test";
import { DESKTOP } from "@earendil-works/pi-roam/v1/testing";
import {
	BROWSER,
	blank,
	folder,
	hide,
	inputs,
	log,
	near,
	news,
	openScreen,
	page,
	showScreen,
	takeControl,
	until,
	views,
	watching,
} from "./screen-page.ts";

it("stops the driver's pictures and lets everything go when the tab closes", BROWSER, async () => {
	await openScreen(DESKTOP);
	await showScreen();
	await takeControl();
	const shift = { type: "rawKeyDown", key: "Shift", code: "ShiftLeft", modifiers: 8 };
	await page.browser.call("Input.dispatchKeyEvent", shift);
	await until(async () => (await inputs()).length > 0, "Shift down");
	await page.browser.open("about:blank");
	await until(async () => (await log()).includes("unview"), "the stream's end");
	const last = (await log()).filter((line) => line === "unview" || line === "input 07");
	assert.deepEqual(last.slice(-2), ["input 07", "unview"]);
});

it("shows nothing more once someone at the computer stopped it, until the person here asks", BROWSER, async () => {
	await openScreen(DESKTOP);
	await showScreen();
	await takeControl();
	const b = page.browser;
	await news({ stopped: "The user stopped the stream", byPerson: true });
	await b.wait(`document.querySelector('[data-screen-note="stopped_there"]') !== null`);
	await blank();
	await watching();
	const before = await inputs();
	// The notice lies over it: what a page without one would send.
	await b.evaluate(
		`document.querySelector("[data-screen-stage]").dispatchEvent(new WheelEvent("wheel", { bubbles: true, cancelable: true, deltaY: 50, clientX: 400, clientY: 300 }))`,
	);
	// Another tab and back asks for nothing.
	for (const hidden of [true, false]) {
		await hide(hidden);
		await new Promise((resolve) => setTimeout(resolve, 200));
	}
	assert.equal(await views(), 1);
	assert.deepEqual(await inputs(), before);
	await b.click("[data-screen-note] button");
	await b.wait(`document.querySelector("[data-screen] canvas").width === 640`);
	// Of the second view: the first one said it more than once.
	const second = async () => (await log()).slice((await log()).findLastIndex((line) => line.startsWith("view ")));
	await until(async () => (await second()).some((line) => line.startsWith("drawn 6 4")), "all of it drawn");
	await near(440, 240, [255, 255, 0]);
	assert.deepEqual([await views(), b.errors], [2, []]);
});

it("takes the picture and the control away when the screen is locked, and shows it again after", BROWSER, async () => {
	await openScreen(DESKTOP);
	await showScreen();
	await takeControl();
	const b = page.browser;
	await news({ locked: true });
	await blank();
	await watching();
	assert.match(await b.text("[data-screen-note]"), /locked/);
	await news({ locked: false });
	await b.wait(`document.querySelector("[data-screen] canvas").width === 640`);
	await b.wait(`document.querySelector("[data-screen-note]") === null`);
	await watching();
	// Another view, not the old one going on.
	assert.deepEqual([await views(), b.errors], [2, []]);
});

it("shows nothing of a picture that was still coming when the screen was locked", BROWSER, async () => {
	await openScreen(DESKTOP);
	await showScreen();
	const b = page.browser;
	const line = (text: string) => appendFile(join(folder, "news"), `${text}\n`);
	// Without a lock such a picture is drawn: its last piece alone makes it one.
	await line("half");
	await b.evaluate(`document.querySelector("[data-screen] canvas").width = 0`);
	await line("rest");
	await b.wait(`document.querySelector("[data-screen] canvas").width === 640`);
	await line("half");
	await news({ locked: true });
	await blank();
	await line("rest");
	await new Promise((resolve) => setTimeout(resolve, 400));
	assert.equal(await b.evaluate(`document.querySelector("[data-screen] canvas").width`), 0);
	assert.match(await b.text("[data-screen-note]"), /locked/);
});

it("forgets a lock with the view it was of, and keeps no picture on a page nobody sees", BROWSER, async () => {
	await openScreen(DESKTOP);
	await showScreen();
	const b = page.browser;
	await news({ locked: true });
	await blank();
	await hide(true);
	await until(async () => (await log()).includes("unview"), "the view's end");
	// Unlocked meanwhile: nobody was told.
	await hide(false);
	await b.wait(`document.querySelector("[data-screen] canvas").width === 640`);
	await b.wait(`document.querySelector("[data-screen-note]") === null`);
	await hide(true);
	await blank();
	assert.deepEqual(b.errors, []);
});

it("offers to try again when the screen was locked just as it was asked for", BROWSER, async () => {
	process.env.STAND_IN_LOCKS = join(folder, "locks");
	try {
		await writeFile(join(folder, "locks"), "");
		await openScreen(DESKTOP);
		const b = page.browser;

		await b.wait(`document.querySelector('[data-screen-note="locked"] button') !== null`);
		await rm(join(folder, "locks"));
		await b.click(`[data-screen-note="locked"] button`);
		await b.wait(`document.querySelector("[data-screen] canvas").width === 640`);
		assert.deepEqual(b.errors, []);
	} finally {
		delete process.env.STAND_IN_LOCKS;
	}
});

it("offers a way back to the computer list when a screen fails", BROWSER, async () => {
	process.env.STAND_IN_LOCKS = join(folder, "locks");
	try {
		await writeFile(join(folder, "locks"), "");
		await openScreen(DESKTOP);
		const b = page.browser;
		await b.wait(`document.querySelector('[data-screen-note="locked"] [data-screen-back]') !== null`);
		assert.match(await b.text("[data-screen-note]"), /Try again/);
		assert.match(await b.text("[data-screen-back]"), /Back to machine list/);
		await b.click("[data-screen-back]");
		await b.wait(`document.querySelector("[data-screen-choice] [data-screen-machine]") !== null`);
		assert.deepEqual(b.errors, []);
	} finally {
		delete process.env.STAND_IN_LOCKS;
	}
});

for (const [name, value] of [
	["never answers", "slow"],
	["sends no picture", "mute"],
] as const)
	it(`says why there is no picture and asks again by itself: the computer ${name}`, BROWSER, async () => {
		const file = join(folder, value);
		process.env[`STAND_IN_${value.toUpperCase()}`] = file;
		try {
			await writeFile(file, "");
			await openScreen(DESKTOP);
			const b = page.browser;
			await b.wait(`document.querySelector("[data-screen-again]")?.textContent.includes("no picture yet")`);
			await rm(file);
			await b.wait(`document.querySelector("[data-screen] canvas")?.width === 640`);
			await b.wait(`document.querySelector("[data-screen-note]") === null`);
			assert.deepEqual(b.errors, []);
		} finally {
			delete process.env[`STAND_IN_${value.toUpperCase()}`];
		}
	});
