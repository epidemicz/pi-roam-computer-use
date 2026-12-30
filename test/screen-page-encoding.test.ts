// The screen sheet's encoder choice, in a real browser: the choice is remembered and starts another view with it.

import assert from "node:assert/strict";
import { it } from "node:test";
import { DESKTOP } from "@earendil-works/pi-roam/v1/testing";
import { BROWSER, log, openScreen, page, showScreen, until, views } from "./screen-page.ts";

it("chooses software encoding and asks for a new view with it", BROWSER, async () => {
	await openScreen(DESKTOP);
	await showScreen();
	const b = page.browser;
	await b.click("[data-screen-more]");
	await b.wait(`document.querySelector("[data-screen-encoding]") !== null`);
	await b.click("[data-screen-encoding]");
	await b.wait(`document.querySelector('[data-pick-option="software"]') !== null`);
	await b.click(`[data-pick-option="software"]`);
	await b.wait(`document.querySelector("[data-screen-encoding]")?.textContent?.includes("Software only") === true`);
	await until(async () => (await log()).includes("view h264 true software"), "the software view");
	assert.ok((await views()) >= 2);
	assert.deepEqual(b.errors, []);
});
